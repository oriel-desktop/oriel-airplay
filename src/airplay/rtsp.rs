//! The control connection: requests that look like HTTP's, with a `CSeq`
//! that the answer gives back.

use std::io::{Error, ErrorKind, Result};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::digest::{Challenge, Login};

/// How long a receiver may take to answer. Some think before `pair-setup`.
const PATIENCE: Duration = Duration::from_secs(10);
/// The most an answer may be: `/info` is the largest, and a few kilobytes.
const MAX_ANSWER: usize = 1024 * 1024;

pub const OCTETS: &str = "application/octet-stream";
pub const PLIST: &str = "application/x-apple-binary-plist";

#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    /// Whether the request went through. That is not always 200: TCL's
    /// televisions answer `RECORD` with 206.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        let found = headers.find(|(key, _)| key.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.as_str())
    }
}

/// Reads an answer from the start of `bytes`, if all of it is there,
/// with how long it was.
fn parse(bytes: &[u8]) -> Result<Option<(Answer, usize)>> {
    let bad = |what: &str| Error::new(ErrorKind::InvalidData, what.to_owned());
    let Some(end) = bytes.windows(4).position(|four| four == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = std::str::from_utf8(&bytes[..end]).map_err(|_| bad("an answer is not text"))?;
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|line| line.split(' ').nth(1));
    let status = status.and_then(|status| status.parse().ok());
    let status = status.ok_or_else(|| bad("an answer has no status"))?;
    let headers: Vec<_> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let mut answer = Answer {
        status,
        headers,
        body: Vec::new(),
    };
    let length = answer.header("Content-Length").unwrap_or("0");
    let length: usize = length.parse().map_err(|_| bad("a length is no number"))?;
    let start = end + 4;
    let Some(body) = bytes.get(start..start + length) else {
        return Ok(None);
    };
    answer.body = body.to_vec();
    Ok(Some((answer, start + length)))
}

pub struct Rtsp {
    stream: TcpStream,
    cseq: u32,
    /// What came in past the last answer.
    read: Vec<u8>,
    /// What every request says about who it is from.
    agent: String,
    /// What to say if a receiver asks for a password.
    password: Option<String>,
    /// The way in, once a receiver has asked for one.
    login: Option<Login>,
}

impl Rtsp {
    pub fn new(stream: TcpStream, agent: String, password: Option<&str>) -> Self {
        Self {
            stream,
            cseq: 0,
            read: Vec::new(),
            agent,
            password: password.map(str::to_owned),
            login: None,
        }
    }

    /// Asks. Any request may be turned down for want of a password,
    /// whichever comes first on a given receiver, and is then asked once
    /// more with it. The same goes for a nonce that ran out.
    pub async fn ask(
        &mut self,
        method: &str,
        path: &str,
        kind: Option<&str>,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Answer> {
        let answer = self.ask_once(method, path, kind, extra, body).await?;
        let challenge = answer.header("WWW-Authenticate").and_then(Challenge::read);
        match (answer.status, challenge, &self.password) {
            (401, Some(challenge), Some(password)) => {
                self.login = Some(Login::new(challenge, password));
                self.ask_once(method, path, kind, extra, body).await
            }
            _ => Ok(answer),
        }
    }

    async fn ask_once(
        &mut self,
        method: &str,
        path: &str,
        kind: Option<&str>,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Answer> {
        self.cseq += 1;
        let mut head = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: {}\r\nContent-Length: {}\r\n",
            self.cseq,
            self.agent,
            body.len()
        );
        if let Some(kind) = kind {
            head.push_str(&format!("Content-Type: {kind}\r\n"));
        }
        if let Some(login) = &self.login {
            head.push_str(&format!(
                "Authorization: {}\r\n",
                login.authorization(method, path)
            ));
        }
        for (name, value) in extra {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut request = head.into_bytes();
        request.extend_from_slice(body);
        self.stream.write_all(&request).await?;
        timeout(PATIENCE, self.answer())
            .await
            .map_err(|_| Error::new(ErrorKind::TimedOut, format!("{method} got no answer")))?
    }

    async fn answer(&mut self) -> Result<Answer> {
        loop {
            if let Some((answer, used)) = parse(&self.read)? {
                self.read.drain(..used);
                return Ok(answer);
            }
            if self.read.len() > MAX_ANSWER {
                return Err(Error::new(ErrorKind::InvalidData, "an answer is too long"));
            }
            if self.stream.read_buf(&mut self.read).await? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
        }
    }

    /// The address this end of the connection has.
    pub fn local(&self) -> Result<std::net::SocketAddr> {
        self.stream.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_when_they_are_whole() {
        let text = b"RTSP/1.0 200 OK\r\nCSeq: 2\r\ncontent-length: 3\r\n\r\nabcRTSP";
        let (answer, used) = parse(text).unwrap().unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.header("Content-Length"), Some("3"));
        assert_eq!(answer.body, b"abc");
        assert_eq!(used, text.len() - 4);
        assert!(parse(&text[..used - 1]).unwrap().is_none());
        assert!(parse(b"RTSP/1.0 200").unwrap().is_none());
    }

    /// Answers each request in turn, and hands back what was asked.
    async fn receiver(answers: &'static [&'static str]) -> (Rtsp, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut asked = String::new();
            for answer in answers {
                let mut buffer = [0; 2048];
                let length = stream.read(&mut buffer).await.unwrap();
                asked.push_str(&String::from_utf8_lossy(&buffer[..length]));
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
            asked
        });
        let stream = TcpStream::connect(address).await.unwrap();
        (Rtsp::new(stream, "test".to_owned(), Some("secret")), task)
    }

    const TURNED_DOWN: &str = "RTSP/1.0 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"airplay\", nonce=\"abc\"\r\n\r\n";
    const FINE: &str = "RTSP/1.0 200 OK\r\n\r\n";

    #[tokio::test]
    async fn any_request_is_asked_again_with_the_password() {
        let (mut rtsp, asked) = receiver(&[TURNED_DOWN, FINE, FINE]).await;
        let answer = rtsp.ask("GET", "/info", None, &[], &[]).await.unwrap();
        assert_eq!(answer.status, 200);
        // From then on it is said without being asked for.
        rtsp.ask("POST", "/x", None, &[], &[]).await.unwrap();
        let asked = asked.await.unwrap();
        assert_eq!(asked.matches("Authorization: Digest").count(), 2);
        assert!(!asked.contains("secret"));
    }

    #[tokio::test]
    async fn a_password_that_will_not_do_is_tried_once() {
        let (mut rtsp, asked) = receiver(&[TURNED_DOWN, TURNED_DOWN]).await;
        let answer = rtsp.ask("GET", "/info", None, &[], &[]).await.unwrap();
        assert_eq!(answer.status, 401);
        assert_eq!(asked.await.unwrap().matches("GET /info").count(), 2);
    }

    #[test]
    fn nonsense_is_an_error() {
        assert!(parse(b"nonsense\r\n\r\n").is_err());
        assert!(parse(b"RTSP/1.0 200 OK\r\nContent-Length: x\r\n\r\n").is_err());
    }
}
