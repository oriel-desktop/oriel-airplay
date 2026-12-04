//! The password of a receiver: HTTP's digest login, RFC 2617, in its first
//! form with MD5. The receiver names a nonce; the password is proved
//! by a hash of it, and does not go over the network.

use md5::{Digest, Md5};

/// What receivers take the user to be. They ask only for a password.
const USER: &str = "AirPlay";

/// What a receiver says when it turns down a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    realm: String,
    nonce: String,
}

/// What `connect` fails with when a receiver wants a password it was not
/// given, or that was wrong.
#[derive(Debug)]
pub struct WantsPassword;

impl std::fmt::Display for WantsPassword {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        to.write_str("the receiver wants a password")
    }
}

impl std::error::Error for WantsPassword {}

impl WantsPassword {
    pub fn error() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, Self)
    }
}

/// The value of `name=value` in a header, in quotes or not. A name has
/// to be whole: `nonce` is not found in `cnonce`, and commas in quotes
/// do not end anything.
fn parameter(header: &str, name: &str) -> Option<String> {
    let mut quoted = false;
    let parts = header.split(|letter| {
        if letter == '"' {
            quoted = !quoted;
        }
        letter == ',' && !quoted
    });
    let mut pairs = parts.filter_map(|part| part.split_once('='));
    let found = pairs.find(|(key, _)| key.trim().eq_ignore_ascii_case(name))?;
    Some(found.1.trim().trim_matches('"').to_owned())
}

impl Challenge {
    /// Reads a `WWW-Authenticate` header, if it asks for this kind.
    pub fn read(header: &str) -> Option<Self> {
        let scheme = header.get(..7)?;
        if !scheme.eq_ignore_ascii_case("Digest ") {
            return None;
        }
        let rest = &header[7..];
        Some(Self {
            realm: parameter(rest, "realm")?,
            nonce: parameter(rest, "nonce")?,
        })
    }
}

fn md5(text: &str) -> String {
    let hash = Md5::digest(text);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What proves the password, for as long as the nonce lasts.
#[derive(Clone, Debug)]
pub struct Login {
    challenge: Challenge,
    /// The hash of the password; the password is not kept.
    secret: String,
}

impl Login {
    pub fn new(challenge: Challenge, password: &str) -> Self {
        let secret = md5(&format!("{USER}:{}:{password}", challenge.realm));
        Self { challenge, secret }
    }

    /// The `Authorization` header of a request. Receivers read its
    /// fields in this order, and no other.
    pub fn authorization(&self, method: &str, uri: &str) -> String {
        let Challenge { realm, nonce } = &self.challenge;
        let request = md5(&format!("{method}:{uri}"));
        let response = md5(&format!("{}:{nonce}:{request}", self.secret));
        format!(
            "Digest username=\"{USER}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\""
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_is_read() {
        let challenge = Challenge::read("Digest realm=\"raop\", nonce=\"abc\"").unwrap();
        assert_eq!(challenge.realm, "raop");
        assert_eq!(challenge.nonce, "abc");
        assert_eq!(Challenge::read("Basic realm=\"raop\""), None);
        assert_eq!(Challenge::read("Digest realm=\"raop\""), None);
        // As Apple TVs say it, and written otherwise.
        let other = Challenge::read("DIGEST cnonce=\"no\", nonce=\"a,b\", realm=air").unwrap();
        assert_eq!(other.nonce, "a,b");
        assert_eq!(other.realm, "air");
    }

    /// Worked out by hand, from the three hashes the RFC defines.
    #[test]
    fn the_response_is_the_rfc_s() {
        let challenge = Challenge {
            realm: "raop".to_owned(),
            nonce: "abc".to_owned(),
        };
        let line = Login::new(challenge, "secret").authorization("SETUP", "rtsp://h/1");
        let first = md5("AirPlay:raop:secret");
        let second = md5("SETUP:rtsp://h/1");
        let response = md5(&format!("{first}:abc:{second}"));
        assert!(line.ends_with(&format!("response=\"{response}\"")));
        assert!(!line.contains("secret"));
    }

    #[test]
    fn hashes_are_md5() {
        assert_eq!(md5("abc"), "900150983cd24fb0d6963f7d28e17f72");
    }
}
