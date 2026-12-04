//! One cast: a screen going to a receiver. The picture is copied on one
//! thread and encoded on another, and what comes of that is sent by a task
//! beside the service, which hears from it through [`Report`]s.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval, timeout};

use crate::airplay::audio::LATENCY;
use crate::airplay::{mirror, ntp, session};
use crate::audio;
use crate::capture::{Latest, wayland};
use crate::encode::{Encoded, Encoder, Quality, fitted, nal};
use crate::inhibit;

/// How many pictures may wait to go out. Past this the network is not
/// keeping up, and what is late is better dropped.
const QUEUE: usize = 8;
/// Pictures a second there are at least, repeating the last if nothing
/// changed: a receiver that hears nothing can take it for a lost sender.
const LEAST_FPS: u32 = 5;
/// How often the receiver is told what time the sound is: often at
/// first, while it finds its footing, and then only so that it stays.
const SYNC: Duration = Duration::from_secs(1);
const FIRST_SYNCS: Duration = Duration::from_millis(200);
const FIRST_SYNCS_FOR: Duration = Duration::from_secs(5);
/// How long a receiver may take to accept a picture. Past this it has
/// stopped reading, and only a timeout will tell: the network will hold on
/// to it for many minutes more.
const SEND_PATIENCE: Duration = Duration::from_secs(2);
/// How long someone gets to give a password.
const PASSWORD: Duration = Duration::from_secs(120);
/// How long a receiver gets to answer that it is over.
const GOODBYE: Duration = Duration::from_millis(250);
/// How long a screen may stay silent at the very start.
const FIRST_PICTURE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Connecting,
    /// The receiver wants a password, or the one given was wrong.
    NeedsPassword,
    Live,
    Stopped,
    Failed,
}

/// What the service tells of a cast.
#[derive(Clone, Debug, Serialize)]
pub struct Cast {
    pub id: u64,
    pub output: String,
    /// Who it goes to, as shown.
    pub device: String,
    pub address: String,
    pub protocol: &'static str,
    pub state: State,
    /// What is being sent.
    pub size: Option<(u32, u32)>,
    pub error: Option<String>,
}

/// What a cast tells the service.
#[derive(Debug)]
pub struct Report {
    pub id: u64,
    pub state: State,
    pub size: Option<(u32, u32)>,
    pub error: Option<String>,
}

/// What it takes to start one.
#[derive(Clone, Debug)]
pub struct Plan {
    pub id: u64,
    pub output: String,
    pub address: SocketAddr,
    pub name: String,
    pub quality: Quality,
    /// What to say if the receiver asks, if that is known beforehand.
    pub password: Option<String>,
    /// Where the sound comes from, if there is to be any.
    pub sound: Option<audio::Source>,
}

/// What can be told to a cast under way.
pub struct Handle {
    stop: oneshot::Sender<()>,
    passwords: mpsc::UnboundedSender<String>,
}

impl Handle {
    pub fn stop(self) {
        let _ = self.stop.send(());
    }

    /// Answers a cast that is waiting for a password.
    pub fn password(&self, password: String) {
        let _ = self.passwords.send(password);
    }
}

/// Starts a cast, which from here on says how it is doing.
pub fn start(plan: Plan, reports: mpsc::UnboundedSender<Report>) -> Handle {
    let (stop, stopped) = oneshot::channel();
    let (passwords, answers) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let id = plan.id;
        let end = run(plan, stopped, answers, &reports).await;
        let (state, error) = match end {
            Ok(()) => (State::Stopped, None),
            Err(error) => (State::Failed, Some(error)),
        };
        let _ = reports.send(Report {
            id,
            state,
            size: None,
            error,
        });
    });
    Handle { stop, passwords }
}

fn describe(error: io::Error) -> String {
    error.to_string()
}

/// What the service and the encoder's thread have to say to each other.
struct Signals {
    stop: Arc<AtomicBool>,
    /// The next frame must be one a receiver can start from.
    key: Arc<AtomicBool>,
}

/// The first picture tells how large the screen is, and so what to encode.
fn encoding(
    output: String,
    quality: Quality,
    signals: Signals,
) -> (
    mpsc::Receiver<Encoded>,
    oneshot::Receiver<(u32, u32)>,
    oneshot::Receiver<String>,
) {
    let (pictures, received) = mpsc::channel(QUEUE);
    let (sized, size) = oneshot::channel();
    let (failure, failed) = oneshot::channel();
    std::thread::spawn(move || {
        let error = encode_thread(&output, quality, &signals, pictures, sized);
        // Past this nothing is left to feed it, so the capture stops too.
        signals.stop.store(true, Ordering::Relaxed);
        if let Err(error) = error {
            let _ = failure.send(error);
        }
    });
    (received, size, failed)
}

fn encode_thread(
    output: &str,
    quality: Quality,
    signals: &Signals,
    pictures: mpsc::Sender<Encoded>,
    sized: oneshot::Sender<(u32, u32)>,
) -> Result<(), String> {
    let stop = &signals.stop;
    let latest = Latest::new();
    let no_gpu = Arc::new(AtomicBool::new(!quality.hardware));
    let every = Duration::from_secs(1) / quality.fps.max(1);
    let capture = {
        let (output, latest, stop) = (output.to_owned(), latest.clone(), stop.clone());
        let no_gpu = no_gpu.clone();
        std::thread::spawn(move || {
            let end = wayland::run(&output, every, latest, &stop, no_gpu, None);
            stop.store(true, Ordering::Relaxed);
            end
        })
    };
    let end = encode_loop(&latest, quality, signals, &no_gpu, &pictures, sized);
    stop.store(true, Ordering::Relaxed);
    let captured = capture
        .join()
        .unwrap_or_else(|_| Err("capturing failed".to_owned()));
    // What ended the capture is what is worth saying.
    captured.and(end)
}

/// An encoder, and the size it encodes at.
pub type Started = (Encoder, (u32, u32));

/// The first picture says what to encode it with. One on the GPU that
/// the hardware will not take sends the capture back to memory, and what
/// comes next is the first.
pub fn first_encoder(
    latest: &Latest,
    quality: Quality,
    stop: &AtomicBool,
    no_gpu: &AtomicBool,
) -> Result<Option<Started>, String> {
    let started = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if started.elapsed() > FIRST_PICTURE {
            return Err("the screen gives no picture".to_owned());
        }
        let Some(picture) = latest.take(Duration::from_millis(100)) else {
            continue;
        };
        let size = fitted((picture.width, picture.height), quality.max_height);
        match Encoder::new(&picture, size, quality) {
            Ok(mut encoder) => {
                encoder.update(&picture)?;
                return Ok(Some((encoder, size)));
            }
            Err(error) if picture.gpu.is_some() => {
                eprintln!("oriel-airplay: going without the GPU: {error}");
                no_gpu.store(true, Ordering::Relaxed);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn encode_loop(
    latest: &Latest,
    quality: Quality,
    signals: &Signals,
    no_gpu: &AtomicBool,
    pictures: &mpsc::Sender<Encoded>,
    sized: oneshot::Sender<(u32, u32)>,
) -> Result<(), String> {
    let stop = &*signals.stop;
    let Some((mut encoder, size)) = first_encoder(latest, quality, stop, no_gpu)? else {
        return Ok(());
    };
    let _ = sized.send(size);

    let least = Duration::from_secs(1) / LEAST_FPS;
    while !stop.load(Ordering::Relaxed) {
        if signals.key.swap(false, Ordering::Relaxed) {
            encoder.want_key();
        }
        let time = ntp::frame_time(LATENCY);
        if let Some(encoded) = encoder.encode(time)? {
            match pictures.try_send(encoded) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => encoder.want_key(),
                Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
            }
        }
        if let Some(picture) = latest.take(least) {
            encoder.update(&picture)?;
        }
    }
    Ok(())
}

/// Sends one picture. Until a key frame has gone out nothing else may.
async fn send(
    video: &mut tokio::net::TcpStream,
    cipher: &mut mirror::Cipher,
    encoded: &Encoded,
    size: (u32, u32),
) -> io::Result<()> {
    let units = nal::units(&encoded.stream);
    if encoded.key
        && let Some((sps, pps)) = nal::parameters(&units)
    {
        let packet = mirror::codec_packet(sps, pps, size, encoded.time);
        video.write_all(&packet).await?;
    }
    let picture = nal::length_prefixed(&units);
    let packet = mirror::video_packet(cipher, &picture, encoded.key, encoded.time);
    video.write_all(&packet).await
}

/// The next frame of sound, or never when there is none.
async fn next_sound(sounds: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match sounds {
        Some(sounds) => sounds.recv().await,
        None => std::future::pending().await,
    }
}

/// What the receiver asks on the socket beside the sound, or never when
/// there is none.
async fn request(media: &session::Media, into: &mut [u8]) -> io::Result<usize> {
    match &media.sound {
        Some(sound) => sound.control.recv(into).await,
        None => std::future::pending().await,
    }
}

async fn run(
    plan: Plan,
    mut stopped: oneshot::Receiver<()>,
    mut answers: mpsc::UnboundedReceiver<String>,
    reports: &mpsc::UnboundedSender<Report>,
) -> Result<(), String> {
    let Plan {
        id,
        output,
        address,
        name,
        quality,
        mut password,
        sound,
    } = plan;
    let stop = Arc::new(AtomicBool::new(false));
    // Whichever way this ends, the threads are told.
    struct Halt(Arc<AtomicBool>);
    impl Drop for Halt {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _halt = Halt(stop.clone());

    // The picture first: a screen that cannot be had is better found out
    // before a receiver is taken over.
    let key = Arc::new(AtomicBool::new(false));
    let signals = Signals {
        stop: stop.clone(),
        key: key.clone(),
    };
    let (mut pictures, size, mut failed) = encoding(output, quality, signals);
    let size = tokio::select! {
        size = size => size.ok(),
        _ = &mut stopped => return Ok(()),
    };
    let Some(size) = size else {
        return Err(failed
            .try_recv()
            .unwrap_or_else(|_| "the screen gives no picture".to_owned()));
    };

    // No sound to be had is no reason to go without the picture.
    let sound = sound.and_then(|source| {
        audio::start(&source, stop.clone())
            .map_err(|error| eprintln!("oriel-airplay: going without sound: {error}"))
            .ok()
    });
    let codec = sound.as_ref().map(|sound| sound.codec);
    let mut sounds = sound.map(|sound| sound.packets);
    let session = loop {
        let connecting = session::connect(address, &name, password.as_deref(), codec);
        let attempt = tokio::select! {
            session = connecting => session,
            _ = &mut stopped => return Ok(()),
        };
        let error = match attempt {
            Ok(session) => break session,
            Err(error) if session::wants_password(&error) => error,
            Err(error) => return Err(describe(error)),
        };
        // A password that was tried and turned down is said to be wrong.
        let wrong = password.take().map(|_| "the password is wrong".to_owned());
        let _ = reports.send(Report {
            id,
            state: State::NeedsPassword,
            size: None,
            error: wrong,
        });
        password = tokio::select! {
            answer = timeout(PASSWORD, answers.recv()) => match answer {
                Ok(answer) => answer,
                Err(_) => return Err(describe(error)),
            },
            _ = &mut stopped => return Ok(()),
        };
    };
    // What was encoded while waiting is old. The receiver is waiting for
    // the picture now, and the next key frame need not wait its turn.
    while pictures.try_recv().is_ok() {}
    key.store(true, Ordering::Relaxed);
    let _awake = inhibit::hold("A screen is being cast").await;
    let _ = reports.send(Report {
        id,
        state: State::Live,
        size: Some(size),
        error: None,
    });

    let (mut media, mut control) = session.start();
    if media.sound.is_none() {
        sounds = None;
    }
    // Sound that waited for the receiver is old too.
    while sounds
        .as_mut()
        .is_some_and(|sounds| sounds.try_recv().is_ok())
    {}
    let settled = Instant::now() + FIRST_SYNCS_FOR;
    let mut sync = interval(FIRST_SYNCS);
    sync.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut asked = [0; 16];
    // Pictures that waited for the receiver are old, and it needs a key
    // frame to start from anyway.
    let mut started = false;
    let end = loop {
        tokio::select! {
            encoded = pictures.recv() => {
                let Some(encoded) = encoded else {
                    break Err(failed.try_recv().unwrap_or_else(|_| "the encoder stopped".to_owned()));
                };
                started = started || encoded.key;
                if started {
                    let sent = send(&mut media.video, &mut media.cipher, &encoded, size);
                    match timeout(SEND_PATIENCE, sent).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => break Err(format!("the receiver is gone: {error}")),
                        // Part of a packet may have gone, so that is the
                        // end of this stream either way.
                        Err(_) => break Err("the receiver stopped taking the picture".to_owned()),
                    }
                }
            }
            Some(frame) = next_sound(&mut sounds) => {
                if let Some(sound) = &mut media.sound {
                    let packet = sound.stream.packet(&frame);
                    // Sound that does not arrive is asked for again.
                    let _ = sound.data.send(&packet).await;
                }
            }
            _ = sync.tick(), if sounds.is_some() => {
                if let Some(sound) = &mut media.sound {
                    let packet = sound.stream.sync(ntp::now());
                    let _ = sound.control.send(&packet).await;
                }
                if sync.period() != SYNC && Instant::now() > settled {
                    sync = interval(SYNC);
                    sync.set_missed_tick_behavior(MissedTickBehavior::Delay);
                }
            }
            length = request(&media, &mut asked) => {
                if let (Ok(length), Some(sound)) = (length, &media.sound) {
                    for packet in sound.stream.resend(&asked[..length]) {
                        let _ = sound.control.send(&packet).await;
                    }
                }
            }
            why = &mut control.lost => {
                break Err(why.unwrap_or_else(|_| "the receiver is gone".to_owned()));
            }
            _ = &mut stopped => break Ok(()),
        }
    };
    // Also when the screen is what failed; a receiver that is gone does
    // not answer, and is not waited for long.
    control.goodbye(GOODBYE).await;
    end
}
