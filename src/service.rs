//! The service itself: one task that holds everything that is known and
//! changes it, one thing at a time, as requests, sightings and casts come
//! in. Everything else runs beside it and sends it messages.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use crate::capture::wayland;
use crate::cast::{self, Cast, Handle, Plan, Report, State};
use crate::discovery::Device;
use crate::discovery::mdns::{Mdns, Sighting};
use crate::ipc::{self, Asked, BACKLOG, Refusal, Request};
use crate::settings::{self, Settings};

/// How long looking for receivers goes on unless asked again. A window
/// that went away cannot say so.
const DISCOVERY: Duration = Duration::from_secs(5 * 60);

/// Where a service keeps what it needs.
pub struct Paths {
    pub socket: PathBuf,
    pub settings: PathBuf,
}

struct Service {
    paths: Paths,
    settings: Settings,
    mdns: Option<Mdns>,
    discovering_until: Option<Instant>,
    devices: HashMap<String, Device>,
    casts: HashMap<u64, Cast>,
    handles: HashMap<u64, Handle>,
    next_cast: u64,
    subscribers: Vec<mpsc::Sender<String>>,
    reports: mpsc::UnboundedSender<Report>,
    sightings: mpsc::UnboundedSender<Sighting>,
}

/// An event as a line.
fn event(name: &str, body: &impl Serialize) -> String {
    let mut value = serde_json::to_value(body).expect("what is told is plain data");
    if let Value::Object(object) = &mut value {
        object.insert("event".to_owned(), name.into());
    }
    value.to_string()
}

/// Sleeps until a moment, or for ever if there is none.
async fn until(moment: Option<Instant>) {
    match moment {
        Some(moment) => sleep_until(moment).await,
        None => std::future::pending().await,
    }
}

/// Runs the service until told to stop.
pub async fn run(paths: Paths) -> std::io::Result<()> {
    let listener = ipc::listen(&paths.socket).await?;
    let (asked, mut requests) = mpsc::unbounded_channel();
    tokio::spawn(ipc::serve(listener, asked));

    let (reports, mut reported) = mpsc::unbounded_channel();
    let (sightings, mut seen) = mpsc::unbounded_channel();
    let settings = Settings::load(&paths.settings);
    let mdns = Mdns::new()
        .map_err(|error| eprintln!("oriel-airplay: mDNS: {error}"))
        .ok();
    let mut service = Service {
        paths,
        settings,
        mdns,
        discovering_until: None,
        devices: HashMap::new(),
        casts: HashMap::new(),
        handles: HashMap::new(),
        next_cast: 1,
        subscribers: Vec::new(),
        reports,
        sightings,
    };

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            Some(asked) = requests.recv() => service.answer(asked).await,
            Some(report) = reported.recv() => service.reported(report),
            Some(sighting) = seen.recv() => service.sighted(sighting),
            () = until(service.discovering_until) => {
                service.discover(false);
                service.tell_status();
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
        }
    }

    // Each cast is told, and given a moment to say goodbye to its receiver.
    let handles: Vec<_> = service.handles.drain().collect();
    let waiting = !handles.is_empty();
    for (_, handle) in handles {
        handle.stop();
    }
    if waiting {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let _ = std::fs::remove_file(&service.paths.socket);
    Ok(())
}

impl Service {
    fn status(&self) -> Value {
        json!({
            "discovering": self.discovering_until.is_some(),
            "mdns": self.mdns.is_some(),
            "fps": self.settings.fps,
            "bitrate": self.settings.bitrate,
            "max-height": self.settings.max_height,
            "hardware": self.settings.hardware,
            "audio": self.settings.audio,
        })
    }

    fn tell(&mut self, line: String) {
        // Someone too far behind is told no more, and can come back.
        self.subscribers
            .retain(|subscriber| subscriber.try_send(line.clone()).is_ok());
    }

    fn tell_status(&mut self) {
        let line = event("status", &self.status());
        self.tell(line);
    }

    fn discover(&mut self, on: bool) {
        let Some(mdns) = &self.mdns else {
            return;
        };
        let looking = self.discovering_until.is_some();
        self.discovering_until = on.then(|| Instant::now() + DISCOVERY);
        if on && !looking {
            if let Err(error) = mdns.browse(self.sightings.clone()) {
                eprintln!("oriel-airplay: looking for receivers: {error}");
                self.discovering_until = None;
            }
        } else if !on && looking {
            mdns.stop_browsing();
            let gone: Vec<_> = self.devices.drain().map(|(id, _)| id).collect();
            for id in gone {
                self.tell(event("device-gone", &json!({ "id": id })));
            }
        }
    }

    fn sighted(&mut self, sighting: Sighting) {
        match sighting {
            Sighting::Seen(device) => {
                if self.devices.get(&device.id) != Some(&device) {
                    let line = event("device", &device);
                    self.devices.insert(device.id.clone(), device);
                    self.tell(line);
                }
            }
            Sighting::Lost(id) => {
                if self.devices.remove(&id).is_some() {
                    self.tell(event("device-gone", &json!({ "id": id })));
                }
            }
        }
    }

    fn reported(&mut self, report: Report) {
        let Some(cast) = self.casts.get_mut(&report.id) else {
            return;
        };
        cast.state = report.state;
        cast.size = report.size.or(cast.size);
        cast.error = report.error;
        let line = event("cast", cast);
        if matches!(report.state, State::Stopped | State::Failed) {
            self.casts.remove(&report.id);
            self.handles.remove(&report.id);
        }
        self.tell(line);
    }

    fn start(
        &mut self,
        output: String,
        device: Option<String>,
        address: Option<String>,
    ) -> Result<Value, Refusal> {
        let (shown, address) = match (device, address) {
            (Some(id), None) => {
                let device = self.devices.get(&id);
                let device = device.ok_or_else(|| Refusal::not_found("no such device"))?;
                (device.name.clone(), device.address.clone())
            }
            (None, Some(address)) => (address.clone(), address),
            _ => return Err(Refusal::bad_request("say either device or address")),
        };
        let socket: SocketAddr = address
            .parse()
            .map_err(|_| Refusal::bad_request("an address is ip:port"))?;
        // One receiver shows one thing: a new cast takes the place of the last.
        let replaced = self.casts.values().find(|cast| cast.address == address);
        if let Some(id) = replaced.map(|cast| cast.id)
            && let Some(handle) = self.handles.remove(&id)
        {
            handle.stop();
        }
        let id = self.next_cast;
        self.next_cast += 1;
        let cast = Cast {
            id,
            output: output.clone(),
            device: shown,
            address,
            protocol: "airplay",
            state: State::Connecting,
            size: None,
            error: None,
        };
        let plan = Plan {
            id,
            output,
            address: socket,
            name: settings::machine_name(),
            quality: self.settings.quality(),
            password: None,
            sound: self.settings.sound(),
        };
        let handle = cast::start(plan, self.reports.clone());
        self.handles.insert(id, handle);
        let line = event("cast", &cast);
        self.casts.insert(id, cast);
        self.tell(line);
        Ok(json!(id))
    }

    async fn answer(&mut self, asked: Asked) {
        let Asked {
            request,
            answer,
            events,
        } = asked;
        let result = match request {
            Request::Hello {} => Ok(json!({
                "service": "oriel-airplay",
                "protocol": 1,
                "version": env!("CARGO_PKG_VERSION"),
            })),
            Request::Subscribe {} => {
                // There is room: nothing was sent on a new subscriber.
                let mut lines = vec![event("status", &self.status())];
                lines.extend(self.devices.values().map(|device| event("device", device)));
                lines.extend(self.casts.values().map(|cast| event("cast", cast)));
                if lines.len() < BACKLOG {
                    for line in lines {
                        let _ = events.try_send(line);
                    }
                }
                self.subscribers.push(events);
                Ok(Value::Null)
            }
            Request::Status {} => Ok(self.status()),
            Request::Set {
                fps,
                bitrate,
                max_height,
                hardware,
                audio,
            } => {
                let settings = &mut self.settings;
                settings.fps = fps.unwrap_or(settings.fps).clamp(1, 60);
                settings.bitrate = bitrate.unwrap_or(settings.bitrate).max(100_000);
                settings.max_height = max_height.unwrap_or(settings.max_height).max(144);
                settings.hardware = hardware.unwrap_or(settings.hardware);
                settings.audio = audio.unwrap_or(settings.audio);
                if let Err(error) = self.settings.save(&self.paths.settings) {
                    eprintln!("oriel-airplay: keeping settings: {error}");
                }
                self.tell_status();
                Ok(self.status())
            }
            Request::Discover { on } => {
                self.discover(on);
                self.tell_status();
                Ok(Value::Null)
            }
            Request::Devices {} => {
                let devices: Vec<_> = self.devices.values().collect();
                Ok(json!(devices))
            }
            Request::Outputs {} => {
                // It asks the compositor, which must not hold up the rest.
                tokio::spawn(async move {
                    let outputs = tokio::task::spawn_blocking(wayland::outputs).await;
                    let outputs = outputs.unwrap_or_else(|error| Err(error.to_string()));
                    let _ = answer.send(match outputs {
                        Ok(outputs) => Ok(json!(outputs)),
                        Err(error) => Err(Refusal::failed(error)),
                    });
                });
                return;
            }
            Request::Cast {
                output,
                device,
                address,
            } => self.start(output, device, address),
            Request::Answer { cast, password } => match self.handles.get(&cast) {
                Some(handle) => {
                    handle.password(password);
                    Ok(Value::Null)
                }
                None => Err(Refusal::not_found("no such cast")),
            },
            Request::Stop { cast } => match self.handles.remove(&cast) {
                Some(handle) => {
                    handle.stop();
                    Ok(Value::Null)
                }
                None => Err(Refusal::not_found("no such cast")),
            },
            Request::Casts {} => {
                let casts: Vec<_> = self.casts.values().collect();
                Ok(json!(casts))
            }
        };
        let _ = answer.send(result);
    }
}
