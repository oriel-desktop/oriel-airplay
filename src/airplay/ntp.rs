//! Keeping clocks together. The receiver asks what time it is here, over
//! UDP, every few seconds: it works out how far apart the two clocks are,
//! so as to know when to show the frames, which say when they are from.

use std::time::{SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;

use crate::audio::RATE;

/// From NTP's year 1900 to Unix's 1970, in seconds.
const TO_UNIX: u64 = 2_208_988_800;

/// What time it is, as NTP says it: seconds since 1900 above, and parts of
/// a second in 2³² below.
pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    let since = since.unwrap_or_default();
    let parts = (u64::from(since.subsec_nanos()) << 32) / 1_000_000_000;
    (since.as_secs() + TO_UNIX) << 32 | parts
}

/// The time to stamp a frame with, which says when to show it. It is the
/// same clock, but counted from 1970: receivers add the 70 years to these
/// and not to what they hear over NTP, and would otherwise think frames
/// come from the far future. It is `ahead` from now, in samples of sound,
/// so that a frame comes out with the sound of the same moment.
pub fn frame_time(ahead: u32) -> u64 {
    let parts = (u64::from(ahead) << 32) / u64::from(RATE);
    now() - (TO_UNIX << 32) + parts
}

/// The answer to a request, if it is one.
fn answer(request: &[u8], received: u64, sent: u64) -> Option<[u8; 32]> {
    if request.len() != 32 || request[1] & 0x7f != 0x52 {
        return None;
    }
    let mut reply = [0; 32];
    reply[..4].copy_from_slice(&[0x80, 0xd3, 0x00, 0x07]);
    // When the request left, as it said itself.
    reply[8..16].copy_from_slice(&request[24..32]);
    reply[16..24].copy_from_slice(&received.to_be_bytes());
    reply[24..32].copy_from_slice(&sent.to_be_bytes());
    Some(reply)
}

/// Answers whoever asks, for as long as it is left running.
pub async fn serve(socket: UdpSocket) {
    let mut request = [0; 64];
    while let Ok((length, from)) = socket.recv_from(&mut request).await {
        let received = now();
        if let Some(reply) = answer(&request[..length], received, now()) {
            let _ = socket.send_to(&reply, from).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_gets_its_own_time_back() {
        let mut request = [0u8; 32];
        request[..4].copy_from_slice(&[0x80, 0xd2, 0x00, 0x07]);
        request[24..32].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let reply = answer(&request, 9, 10).unwrap();
        assert_eq!(reply[1], 0xd3);
        assert_eq!(reply[8..16], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(reply[16..24], 9u64.to_be_bytes());
        assert_eq!(reply[24..32], 10u64.to_be_bytes());
    }

    #[test]
    fn anything_else_is_left_alone() {
        assert!(answer(&[0; 32], 0, 0).is_none());
        assert!(answer(&[0x80, 0xd2], 0, 0).is_none());
    }

    #[test]
    fn frames_are_stamped_ahead_by_as_much_as_is_asked() {
        let ahead = frame_time(RATE) as i64 - frame_time(0) as i64;
        let second = 1i64 << 32;
        assert!((ahead - second).abs() < second / 10);
    }

    #[test]
    fn the_time_counts_from_1900() {
        assert!(now() >> 32 > TO_UNIX);
    }
}
