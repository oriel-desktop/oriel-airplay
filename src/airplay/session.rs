//! Going through the whole of setting up a mirroring session, in the order
//! the receiver wants: what it is, pairing, FairPlay, the key and the
//! clock, the video, and then keeping that alive.

use std::io::{Error, Result};
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use plist::{Dictionary, Value};
use rand::rngs::OsRng;
use rand::{Rng, RngCore};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval, timeout};

use super::audio::{Codec, LATENCY, Stream};
use super::digest::WantsPassword;
use super::mirror::{Cipher, session_key, stream_key};
use super::rtsp::{Answer, OCTETS, PLIST, Rtsp};
use super::{ntp, pairing};
use crate::audio::RATE;
use crate::fairplay;

/// What this says it is. Receivers tell senders apart by this, and some
/// words (AirMyPC's) make them leave out the pairing from the key.
const AGENT: &str = "AirPlay/220.68";
const SOURCE_VERSION: &str = "220.68";
/// `features` bit: the receiver wants the older pairing.
const LEGACY_PAIRING: u64 = 1 << 27;
/// How often the receiver is told the sender is still there.
const FEEDBACK: Duration = Duration::from_secs(2);
/// The kinds of stream: mirroring, and sound.
const MIRRORING: u64 = 110;
const SOUND: u64 = 96;

fn failed(what: String) -> Error {
    Error::other(what)
}

/// Whether this is why `connect` failed.
pub fn wants_password(error: &Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<WantsPassword>())
}

fn expect(what: &str, answer: Answer) -> Result<Answer> {
    match answer.status {
        _ if answer.ok() => Ok(answer),
        401 => Err(WantsPassword::error()),
        status => Err(failed(format!("{what}: the receiver said {status}"))),
    }
}

fn encoded(value: Dictionary) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Value::Dictionary(value)
        .to_writer_binary(&mut bytes)
        .map_err(Error::other)?;
    Ok(bytes)
}

fn dictionary(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Dictionary {
    let entries = entries.into_iter();
    entries
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// What a receiver says of itself that matters here.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Abilities {
    pub features: u64,
    /// The size of its screen, when it says.
    pub size: Option<(u32, u32)>,
}

impl Abilities {
    fn read(body: &[u8]) -> Self {
        let Ok(Value::Dictionary(info)) = plist::from_bytes(body) else {
            return Self::default();
        };
        let number = |value: Option<&Value>| value?.as_unsigned_integer();
        let display = info.get("displays").and_then(Value::as_array);
        let display = display.and_then(|displays| displays.first());
        let display = display.and_then(Value::as_dictionary);
        let size = display.and_then(|display| {
            let width = number(display.get("width"))?;
            let height = number(display.get("height"))?;
            Some((width as u32, height as u32))
        });
        let features = info.get("features").and_then(Value::as_signed_integer);
        Self {
            features: features.unwrap_or(0) as u64,
            size,
        }
    }
}

/// A random address of the kind `deviceID` is. It stays the same for as
/// long as this runs: a receiver may tie the password it shows on screen
/// to the one who asked, and make up another for anyone else.
fn device_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let bytes: [u8; 6] = rand::thread_rng().r#gen();
        let parts: Vec<_> = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
        parts.join(":")
    })
}

fn uuid() -> String {
    let bytes: [u8; 16] = rand::thread_rng().r#gen();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    let part = |range: std::ops::Range<usize>| &hex[range];
    format!(
        "{}-{}-{}-{}-{}",
        part(0..8),
        part(8..12),
        part(12..16),
        part(16..20),
        part(20..32)
    )
}

/// The way sound goes to the receiver.
pub struct Sound {
    /// Where packets of sound go.
    pub data: UdpSocket,
    /// Where it is said what time they are, and they are asked for again.
    pub control: UdpSocket,
    pub stream: Stream,
}

/// A task that ends when this does.
struct Owned(JoinHandle<()>);

impl Drop for Owned {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A session under way, once the receiver is waiting for the picture.
pub struct Session {
    rtsp: Rtsp,
    path: String,
    /// What goes to the receiver.
    pub media: Media,
    clock: Owned,
}

/// What goes on while the picture is sent: the streams.
pub struct Media {
    /// Where the packets of [`super::mirror`] go.
    pub video: TcpStream,
    pub cipher: Cipher,
    /// What the receiver took of the sound, if any was offered.
    pub sound: Option<Sound>,
}

/// The control connection, kept alive on a task of its own. A receiver
/// that is slow to answer on it must not hold up the picture, nor
/// the picture a receiver that is waiting to hear from it.
pub struct Control {
    /// Says why, if the receiver stops answering.
    pub lost: oneshot::Receiver<String>,
    /// Sets off the goodbye.
    leaving: oneshot::Sender<()>,
    task: Owned,
    _clock: Owned,
}

impl Control {
    /// Says it is over, and waits for that at most `patience`: a receiver
    /// that is gone does not answer.
    pub async fn goodbye(mut self, patience: Duration) {
        let _ = self.leaving.send(());
        let _ = timeout(patience, &mut self.task.0).await;
    }
}

/// Connects and sets up, up to where the picture can be sent. `name` is
/// what the receiver may show of who is connecting, and `password` what
/// to say if it asks for one. Sound is set up when there is a `sound`
/// codec; a receiver that will not have it gets the picture alone.
pub async fn connect(
    address: SocketAddr,
    name: &str,
    password: Option<&str>,
    sound: Option<Codec>,
) -> Result<Session> {
    let stream = TcpStream::connect(address).await?;
    stream.set_nodelay(true)?;
    let mut rtsp = Rtsp::new(stream, AGENT.to_owned(), password);
    let local = rtsp.local()?;

    let answer = rtsp.ask("GET", "/info", None, &[], &[]).await?;
    // What it says of itself helps, but is not worth giving up over. All
    // that stops here is a receiver that wants a password first.
    let abilities = match answer.status {
        401 => return Err(WantsPassword::error()),
        _ if answer.ok() => Abilities::read(&answer.body),
        status => {
            eprintln!("oriel-airplay: the receiver says nothing of itself: {status}");
            Abilities::default()
        }
    };

    // Nothing says when this may be left out but the bit: with it set a
    // receiver may mix the pairing into the key whether or not there was any.
    let shared = match abilities.features == 0 || abilities.features & LEGACY_PAIRING != 0 {
        true => Some(pairing::pair(&mut rtsp, &SigningKey::generate(&mut OsRng)).await?),
        false => None,
    };

    let mode = rand::thread_rng().gen_range(0..4);
    let first = fairplay::first_message(mode);
    let answer = rtsp
        .ask("POST", "/fp-setup", Some(OCTETS), &[], &first)
        .await?;
    let answer = expect("fp-setup", answer)?;
    if answer.body.len() != 142 {
        return Err(failed("fp-setup: an answer of the wrong size".to_owned()));
    }
    let second = fairplay::second_message(mode);
    let answer = rtsp
        .ask("POST", "/fp-setup", Some(OCTETS), &[], &second)
        .await?;
    expect("fp-setup", answer)?;

    let mut key = [0; 16];
    let mut iv = [0; 16];
    rand::thread_rng().fill_bytes(&mut key);
    rand::thread_rng().fill_bytes(&mut iv);
    let ekey = fairplay::wrap_key(&second, &key);

    let clock = UdpSocket::bind((local.ip(), 0)).await?;
    let timing_port = clock.local_addr()?.port();
    let clock = Owned(tokio::spawn(ntp::serve(clock)));

    let session_id: u32 = rand::thread_rng().r#gen();
    let path = format!("rtsp://{}/{session_id}", local.ip());
    let device = device_id();
    let keys = dictionary([
        ("deviceID", Value::String(device.to_owned())),
        ("macAddress", Value::String(device.to_owned())),
        ("sessionUUID", Value::String(uuid())),
        ("ekey", Value::Data(ekey.to_vec())),
        ("eiv", Value::Data(iv.to_vec())),
        ("et", Value::Integer(32.into())),
        ("isScreenMirroringSession", Value::Boolean(true)),
        ("model", Value::String("oriel-airplay".to_owned())),
        ("name", Value::String(name.to_owned())),
        ("osName", Value::String("Linux".to_owned())),
        ("sourceVersion", Value::String(SOURCE_VERSION.to_owned())),
        ("timingProtocol", Value::String("NTP".to_owned())),
        ("timingPort", Value::Integer(u64::from(timing_port).into())),
    ]);
    let keys = encoded(keys)?;
    let answer = rtsp.ask("SETUP", &path, Some(PLIST), &[], &keys).await?;
    expect("SETUP", answer)?;

    let stream_id = rand::thread_rng().r#gen::<u64>() >> 1;
    let streams = dictionary([(
        "streams",
        Value::Array(vec![Value::Dictionary(dictionary([
            ("type", Value::Integer(MIRRORING.into())),
            ("streamConnectionID", Value::Integer(stream_id.into())),
        ]))]),
    )]);
    let answer = rtsp
        .ask("SETUP", &path, Some(PLIST), &[], &encoded(streams)?)
        .await?;
    let answer = expect("SETUP", answer)?;
    let (port, _) =
        ports(&answer.body, MIRRORING).ok_or_else(|| failed("SETUP: no port".to_owned()))?;

    let mixed = session_key(&key, shared.as_ref());
    let sound = match sound {
        Some(codec) => {
            let stream = Stream::new(mixed, iv, codec);
            set_up_sound(&mut rtsp, &path, address, local, codec, stream).await?
        }
        None => None,
    };

    let extra = [("Range", "npt=0-"), ("RTP-Info", "seq=0;rtptime=0")];
    let answer = rtsp.ask("RECORD", &path, None, &extra, &[]).await?;
    expect("RECORD", answer)?;

    let video = TcpStream::connect((address.ip(), port)).await?;
    video.set_nodelay(true)?;

    let cipher = Cipher::new(stream_key(&mixed, stream_id));
    Ok(Session {
        rtsp,
        path,
        media: Media {
            video,
            cipher,
            sound,
        },
        clock,
    })
}

/// Asks for a stream of sound. A receiver that says no is no reason to
/// give up on the picture.
async fn set_up_sound(
    rtsp: &mut Rtsp,
    path: &str,
    address: SocketAddr,
    local: SocketAddr,
    codec: Codec,
    stream: Stream,
) -> Result<Option<Sound>> {
    let control = UdpSocket::bind((local.ip(), 0)).await?;
    let request = dictionary([(
        "streams",
        Value::Array(vec![Value::Dictionary(dictionary([
            ("type", Value::Integer(SOUND.into())),
            ("ct", Value::Integer(codec.kind().into())),
            ("spf", Value::Integer((codec.frame() as u64).into())),
            ("audioFormat", Value::Integer(codec.format().into())),
            ("sr", Value::Integer(u64::from(RATE).into())),
            ("latencyMin", Value::Integer(u64::from(LATENCY).into())),
            ("latencyMax", Value::Integer(u64::from(LATENCY).into())),
            ("usingScreen", Value::Boolean(true)),
            ("isMedia", Value::Boolean(true)),
            (
                "controlPort",
                Value::Integer(u64::from(control.local_addr()?.port()).into()),
            ),
        ]))]),
    )]);
    let body = encoded(request)?;
    let answer = rtsp.ask("SETUP", path, Some(PLIST), &[], &body).await?;
    let found = answer.ok().then(|| ports(&answer.body, SOUND)).flatten();
    let Some((data_port, Some(control_port))) = found else {
        eprintln!(
            "oriel-airplay: the receiver took no sound: {}",
            answer.status
        );
        return Ok(None);
    };
    let data = UdpSocket::bind((local.ip(), 0)).await?;
    data.connect((address.ip(), data_port)).await?;
    control.connect((address.ip(), control_port)).await?;
    Ok(Some(Sound {
        data,
        control,
        stream,
    }))
}

/// The ports of a stream, from the answer to its `SETUP`.
fn ports(body: &[u8], kind: u64) -> Option<(u16, Option<u16>)> {
    let Value::Dictionary(answer) = plist::from_bytes(body).ok()? else {
        return None;
    };
    let streams = answer.get("streams")?.as_array()?;
    let stream = streams
        .iter()
        .filter_map(Value::as_dictionary)
        .find(|stream| stream.get("type").and_then(Value::as_unsigned_integer) == Some(kind))?;
    let port = |name| u16::try_from(stream.get(name)?.as_unsigned_integer()?).ok();
    Some((port("dataPort")?, port("controlPort")))
}

impl Session {
    /// Parts the streams from the control connection, which from here on
    /// goes by itself.
    pub fn start(self) -> (Media, Control) {
        let (lost_tx, lost) = oneshot::channel();
        let (leaving, left) = oneshot::channel();
        let task = tokio::spawn(keep_alive(self.rtsp, self.path, lost_tx, left));
        let control = Control {
            lost,
            leaving,
            task: Owned(task),
            _clock: self.clock,
        };
        (self.media, control)
    }
}

/// Tells the receiver the sender is still there, without which it gives
/// up after a while, until it is time to say goodbye.
async fn keep_alive(
    mut rtsp: Rtsp,
    path: String,
    lost: oneshot::Sender<String>,
    mut left: oneshot::Receiver<()>,
) {
    let mut feedback = interval(FEEDBACK);
    feedback.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = feedback.tick() => {
                if let Err(error) = rtsp.ask("POST", "/feedback", None, &[], &[]).await {
                    let _ = lost.send(format!("the receiver is gone: {error}"));
                    return;
                }
            }
            _ = &mut left => break,
        }
    }
    let streams = dictionary([(
        "streams",
        Value::Array(vec![Value::Dictionary(dictionary([(
            "type",
            Value::Integer(MIRRORING.into()),
        )]))]),
    )]);
    if let Ok(body) = encoded(streams) {
        let _ = rtsp.ask("TEARDOWN", &path, Some(PLIST), &[], &body).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Connects to something that gives every request the same answer.
    async fn connect_to(answer: &'static str) -> Error {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 2048];
            while stream
                .read(&mut buffer)
                .await
                .is_ok_and(|length| length > 0)
            {
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        match connect(address, "test", None, None).await {
            Err(error) => error,
            Ok(_) => panic!("there was nothing to connect to"),
        }
    }

    #[tokio::test]
    async fn a_receiver_that_says_nothing_of_itself_is_not_given_up_on() {
        let error = connect_to("RTSP/1.0 404 Not Found\r\n\r\n").await;
        // It got as far as the next step.
        assert!(error.to_string().starts_with("pair-setup"), "{error}");
        assert!(!wants_password(&error));
    }

    #[tokio::test]
    async fn a_receiver_that_wants_a_password_first_says_so() {
        let error = connect_to("RTSP/1.0 401 Unauthorized\r\n\r\n").await;
        assert!(wants_password(&error), "{error}");
    }

    #[test]
    fn the_port_is_found_in_the_answer() {
        let streams = dictionary([(
            "streams",
            Value::Array(vec![Value::Dictionary(dictionary([
                ("type", Value::Integer(110u64.into())),
                ("dataPort", Value::Integer(7100u64.into())),
            ]))]),
        )]);
        let body = encoded(streams).unwrap();
        assert_eq!(ports(&body, 110), Some((7100, None)));
        assert_eq!(ports(&body, 96), None);
        assert_eq!(ports(b"nonsense", 110), None);
    }

    #[test]
    fn what_a_receiver_says_of_itself_is_read() {
        let info = dictionary([
            ("features", Value::Integer(0x5a7f_fee6_i64.into())),
            (
                "displays",
                Value::Array(vec![Value::Dictionary(dictionary([
                    ("width", Value::Integer(1920u64.into())),
                    ("height", Value::Integer(1080u64.into())),
                ]))]),
            ),
        ]);
        let abilities = Abilities::read(&encoded(info).unwrap());
        assert!(abilities.features & LEGACY_PAIRING != 0);
        assert_eq!(abilities.size, Some((1920, 1080)));
        assert_eq!(Abilities::read(b"nonsense"), Abilities::default());
    }
}
