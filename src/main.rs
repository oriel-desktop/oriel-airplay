//! Runs the service, or with a subcommand does part of its work by itself,
//! which is how the parts are tried out: `dump` writes what would be sent
//! to a file, and `mirror` casts to an address with no service around.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use oriel_airplay::capture::Latest;
use oriel_airplay::capture::wayland::{self, Timing};
use oriel_airplay::cast::{self, Plan, State};
use oriel_airplay::service::{self, Paths};
use oriel_airplay::settings::{Settings, config_directory, machine_name};

#[derive(Parser)]
#[command(version, about = "Casting for the oriel desktop")]
struct Cli {
    /// The socket to listen on
    #[arg(long, env = "ORIEL_AIRPLAY_SOCKET", global = true)]
    socket: Option<PathBuf>,
    /// The file settings are kept in
    #[arg(long, global = true)]
    settings: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Writes a screen as raw H.264, to see what capturing and encoding make
    Dump {
        /// The screen, as `wl_output` names it
        #[arg(long)]
        output: String,
        /// How many seconds to go on for
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        file: PathBuf,
    },
    /// Casts a screen to a receiver until interrupted
    Mirror {
        /// The screen, as `wl_output` names it
        #[arg(long)]
        output: String,
        /// The receiver, as ip:port
        #[arg(long)]
        address: std::net::SocketAddr,
        /// What to say if the receiver wants a password
        #[arg(long, env = "ORIEL_AIRPLAY_PASSWORD", hide_env_values = true)]
        password: Option<String>,
    },
    /// Lists the screens there are
    Outputs,
}

/// `$XDG_RUNTIME_DIR/oriel/airplay.sock`, beside the compositor's.
fn default_socket() -> Option<PathBuf> {
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    Some(runtime.join("oriel/airplay.sock"))
}

fn dump(output: &str, seconds: u64, file: &PathBuf, settings: &Settings) -> Result<(), String> {
    let quality = settings.quality();
    let latest = Latest::new();
    let stop = Arc::new(AtomicBool::new(false));
    let every = Duration::from_secs(1) / quality.fps;
    let timing = Arc::new(Mutex::new(Timing::default()));
    let no_gpu = Arc::new(AtomicBool::new(!quality.hardware));
    let capture = {
        let (output, latest, stop) = (output.to_owned(), latest.clone(), stop.clone());
        let (no_gpu, timing) = (no_gpu.clone(), Some(timing.clone()));
        std::thread::spawn(move || wayland::run(&output, every, latest, &stop, no_gpu, timing))
    };
    let (mut encoder, size) = cast::first_encoder(&latest, quality, &stop, &no_gpu)?
        .ok_or("the screen gives no picture")?;
    let mut to = std::fs::File::create(file).map_err(|error| error.to_string())?;
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut pictures, mut encoded) = (1, 0);
    let (mut fitting, mut encoding) = (Vec::new(), Vec::new());
    while Instant::now() < end {
        let start = Instant::now();
        if let Some(frame) = encoder.encode(0)? {
            encoding.push(start.elapsed());
            to.write_all(&frame.stream)
                .map_err(|error| error.to_string())?;
            encoded += 1;
        }
        if let Some(picture) = latest.take(every) {
            let start = Instant::now();
            encoder.update(&picture)?;
            fitting.push(start.elapsed());
            pictures += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    capture.join().map_err(|_| "capturing failed")??;
    println!(
        "{} × {} with {}: {pictures} pictures, {encoded} frames",
        size.0,
        size.1,
        encoder.name()
    );
    let timing = timing.lock().expect("nothing panics holding it");
    spread("compositor", timing.waited.clone());
    spread("copying out", timing.copied.clone());
    spread("scaling", fitting);
    spread("encoding", encoding);
    Ok(())
}

/// Says how long something usually takes, and at worst.
fn spread(what: &str, mut times: Vec<Duration>) {
    times.sort();
    let at = |part: f64| times[((times.len() - 1) as f64 * part) as usize];
    if !times.is_empty() {
        let (middle, high, worst) = (at(0.5), at(0.95), at(1.0));
        println!("{what}: median {middle:.1?}, 95% {high:.1?}, worst {worst:.1?}");
    }
}

/// Casts until interrupted, saying how that goes.
async fn mirror(
    output: String,
    address: std::net::SocketAddr,
    password: Option<String>,
    settings: &Settings,
) -> Result<(), String> {
    let (reports, mut reported) = tokio::sync::mpsc::unbounded_channel();
    let plan = Plan {
        id: 1,
        output,
        address,
        name: machine_name(),
        quality: settings.quality(),
        password,
        sound: settings.sound(),
    };
    let mut handle = Some(cast::start(plan, reports));
    loop {
        tokio::select! {
            report = reported.recv() => {
                let report = report.ok_or("the cast ended")?;
                match report.state {
                    State::Live => println!("live: {:?}", report.size),
                    // Here nobody is there to ask.
                    State::NeedsPassword => {
                        return Err(report.error.unwrap_or("the receiver wants a password".to_owned()));
                    }
                    State::Failed => return Err(report.error.unwrap_or_default()),
                    State::Stopped => return Ok(()),
                    State::Connecting => {}
                }
            }
            _ = tokio::signal::ctrl_c() => {
                if let Some(handle) = handle.take() {
                    handle.stop();
                }
            }
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let settings = cli
        .settings
        .unwrap_or_else(|| config_directory().join("oriel-airplay/settings.json"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime should start");
    let end = match cli.command {
        Some(Command::Dump {
            output,
            seconds,
            file,
        }) => dump(&output, seconds, &file, &Settings::load(&settings)),
        Some(Command::Mirror {
            output,
            address,
            password,
        }) => runtime.block_on(mirror(
            output,
            address,
            password,
            &Settings::load(&settings),
        )),
        Some(Command::Outputs) => wayland::outputs().map(|outputs| {
            for output in outputs {
                println!(
                    "{}\t{} × {}\t{}",
                    output.name, output.width, output.height, output.description
                );
            }
        }),
        None => match cli.socket.or_else(default_socket) {
            Some(socket) => runtime
                .block_on(service::run(Paths { socket, settings }))
                .map_err(|error| error.to_string()),
            None => Err("XDG_RUNTIME_DIR is not set".to_owned()),
        },
    };
    match end {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("oriel-airplay: {error}");
            ExitCode::FAILURE
        }
    }
}
