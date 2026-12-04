//! The service's socket, at `$XDG_RUNTIME_DIR/oriel/airplay.sock`: what the
//! desktop's interface talks to. It speaks as the compositor's own socket
//! does: lines of JSON, a request `{"id": …, "do": "…", …}` answered by
//! one line with `ok` or with `err`, which has a `code` (`bad-request`,
//! `not-found` or `failed`) and a `message`; and after `subscribe` a
//! stream of events `{"event": "…", …}`, starting with how things are.
//! `id` can be anything and comes back as it was. A field that is not
//! known is an error, so that mistakes show.
//!
//! The requests are [`Request`], and the events are `status`, `device`,
//! `device-gone` and `cast`; `IPC.md` says all of it.
//!
//! Whoever can connect can do anything here, which includes sending a
//! screen to anything on the network. The socket is the user's own, as is
//! the compositor's, and is only as safe as that.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

/// The most one line may be.
const MAX_LINE: usize = 1024 * 1024;
/// How many lines a subscriber may fall behind before it is let go.
pub const BACKLOG: usize = 4096;

/// What can be asked. Fields that are left out are left as they are.
/// Those with nothing to say are written with braces all the same: serde
/// lets anything through alongside a bare name.
#[derive(Debug, Deserialize)]
#[serde(tag = "do", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    /// What this is.
    Hello {},
    /// From now on, say what happens, starting with how things are.
    Subscribe {},
    /// How things are.
    Status {},
    /// Changes settings, and keeps them. Casts under way go on as they are.
    Set {
        fps: Option<u32>,
        bitrate: Option<u32>,
        #[serde(rename = "max-height")]
        max_height: Option<u32>,
        hardware: Option<bool>,
        audio: Option<bool>,
    },
    /// Starts or stops looking for receivers. It stops by itself after a
    /// few minutes; ask again to go on.
    Discover { on: bool },
    /// The receivers found.
    Devices {},
    /// The screens there are.
    Outputs {},
    /// Casts a screen to a receiver, by `device` as found or directly by
    /// `address`, and answers the number of the cast.
    Cast {
        output: String,
        device: Option<String>,
        address: Option<String>,
    },
    /// Answers a cast that is waiting for a password.
    Answer { cast: u64, password: String },
    /// Ends a cast.
    Stop { cast: u64 },
    /// The casts under way.
    Casts {},
}

/// Why a request did not work.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            code: "bad-request",
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: "not-found",
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            code: "failed",
            message: message.into(),
        }
    }
}

/// A request on its way to the service, and where the answer goes.
pub struct Asked {
    pub request: Request,
    pub answer: oneshot::Sender<Result<Value, Refusal>>,
    /// Where events go, for `subscribe`.
    pub events: mpsc::Sender<String>,
}

/// Makes the socket, unless one is in use. A socket nothing answers on
/// is what a service that died left behind.
pub async fn listen(path: &Path) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if UnixStream::connect(path).await.is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "another oriel-airplay is running",
        ));
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Takes connections for as long as the service runs.
pub async fn serve(listener: UnixListener, asked: mpsc::UnboundedSender<Asked>) {
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(connection(stream, asked.clone()));
    }
}

/// Reads a line, however long it turns out to be, up to the limit.
async fn read_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    line: &mut Vec<u8>,
) -> std::io::Result<bool> {
    line.clear();
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            return Ok(!line.is_empty());
        }
        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let used = newline.map_or(buffer.len(), |at| at + 1);
        line.extend_from_slice(&buffer[..used]);
        reader.consume(used);
        if line.len() > MAX_LINE {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        if newline.is_some() {
            return Ok(true);
        }
    }
}

async fn connection(stream: UnixStream, asked: mpsc::UnboundedSender<Asked>) {
    let (reader, writer) = stream.into_split();
    let (lines, waiting) = mpsc::channel(BACKLOG);
    tokio::spawn(write_all(writer, waiting));

    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    while let Ok(true) = read_line(&mut reader, &mut line).await {
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        let answer = answer(&text, &asked, &lines).await;
        if lines.send(answer).await.is_err() {
            return;
        }
    }
}

async fn write_all(mut writer: OwnedWriteHalf, mut lines: mpsc::Receiver<String>) {
    while let Some(line) = lines.recv().await {
        if writer.write_all(line.as_bytes()).await.is_err()
            || writer.write_all(b"\n").await.is_err()
        {
            return;
        }
    }
}

/// Parses a request. `id` is apart from the rest, and is there to be
/// handed back even when the rest makes no sense.
pub fn parse(line: &str) -> (Option<Value>, Result<Request, Refusal>) {
    let mut value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => return (None, Err(Refusal::bad_request(error.to_string()))),
    };
    let Some(object) = value.as_object_mut() else {
        return (None, Err(Refusal::bad_request("a request is an object")));
    };
    let id = object.remove("id");
    let request =
        serde_json::from_value(value).map_err(|error| Refusal::bad_request(error.to_string()));
    (id, request)
}

async fn answer(
    line: &str,
    asked: &mpsc::UnboundedSender<Asked>,
    events: &mpsc::Sender<String>,
) -> String {
    let (id, request) = parse(line);
    let result = match request {
        Err(refusal) => Err(refusal),
        Ok(request) => {
            let (answer, answered) = oneshot::channel();
            let events = events.clone();
            let _ = asked.send(Asked {
                request,
                answer,
                events,
            });
            answered
                .await
                .unwrap_or_else(|_| Err(Refusal::failed("the service is stopping")))
        }
    };
    let mut reply = match result {
        Ok(value) => json!({ "ok": value }),
        Err(Refusal { code, message }) => json!({ "err": { "code": code, "message": message } }),
    };
    if let Some(id) = id {
        reply["id"] = id;
    }
    reply.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_read_with_their_id_apart() {
        let (id, request) = parse(r#"{"id": 3, "do": "stop", "cast": 9}"#);
        assert_eq!(id, Some(json!(3)));
        assert!(matches!(request, Ok(Request::Stop { cast: 9 })));
    }

    #[test]
    fn optional_fields_can_be_left_out() {
        let (_, request) = parse(r#"{"do": "set", "max-height": 720}"#);
        assert!(matches!(
            request,
            Ok(Request::Set {
                max_height: Some(720),
                fps: None,
                ..
            })
        ));
    }

    #[test]
    fn unknown_fields_and_requests_are_refused() {
        for line in [
            r#"{"do": "status", "extra": 1}"#,
            r#"{"do": "stop", "cast": 1, "extra": 1}"#,
            r#"{"do": "nothing"}"#,
            r#"{"cast": 1}"#,
            r#"{"do": "stop"}"#,
            "[1]",
            "not json",
        ] {
            let (_, request) = parse(line);
            assert_eq!(request.unwrap_err().code, "bad-request", "{line}");
        }
    }
}
