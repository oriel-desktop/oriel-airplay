//! The video connection: packets of a 128-byte header and what it says
//! follows. The header is little-endian, the payload is big-endian
//! lengths and H.264.

use aes::Aes128;
use ctr::cipher::{KeyIvInit, StreamCipher};
use sha2::{Digest, Sha512};

use crate::encode::nal;

const HEADER: usize = 128;

/// What a packet is, as it stands in bytes 4 and 5 of the header.
const VIDEO: [u8; 2] = [0x00, 0x00];
const KEYFRAME: [u8; 2] = [0x00, 0x10];
const CODEC: [u8; 2] = [0x01, 0x00];
/// What stands after that in a codec packet.
const CODEC_OPTION: [u8; 2] = [0x16, 0x01];

/// The key that the streams go by: the one sent in `ekey`, into which a
/// session that paired mixes what that left it with.
pub fn session_key(key: &[u8; 16], shared: Option<&[u8; 32]>) -> [u8; 16] {
    match shared {
        Some(shared) => Sha512::new()
            .chain_update(key)
            .chain_update(shared)
            .finalize()[..16]
            .try_into()
            .expect("it is long enough"),
        None => *key,
    }
}

/// Works out the key of the video from that of the session.
pub fn stream_key(mixed: &[u8; 16], stream: u64) -> ([u8; 16], [u8; 16]) {
    let derive = |name: &str| -> [u8; 16] {
        let name = format!("{name}{stream}");
        let hash = Sha512::new().chain_update(name).chain_update(mixed);
        hash.finalize()[..16].try_into().expect("it is long enough")
    };
    (derive("AirPlayStreamKey"), derive("AirPlayStreamIV"))
}

/// One cipher runs through the whole stream and is not started over from
/// one packet to the next, whatever length they stop at.
pub struct Cipher(ctr::Ctr128BE<Aes128>);

impl Cipher {
    pub fn new((key, iv): ([u8; 16], [u8; 16])) -> Self {
        Self(ctr::Ctr128BE::new(&key.into(), &iv.into()))
    }

    pub fn apply(&mut self, bytes: &mut [u8]) {
        self.0.apply_keystream(bytes);
    }
}

fn header(payload: usize, kind: [u8; 2], option: [u8; 2], time: u64) -> Vec<u8> {
    let mut packet = vec![0; HEADER];
    packet[0..4].copy_from_slice(&(payload as u32).to_le_bytes());
    packet[4..6].copy_from_slice(&kind);
    packet[6..8].copy_from_slice(&option);
    packet[8..16].copy_from_slice(&time.to_le_bytes());
    packet
}

/// Says what the video is like: not encrypted, and sent before each key
/// frame with the same time.
pub fn codec_packet(sps: &[u8], pps: &[u8], (width, height): (u32, u32), time: u64) -> Vec<u8> {
    let record = nal::avc_record(sps, pps);
    let mut packet = header(record.len(), CODEC, CODEC_OPTION, time);
    let (width, height) = (width as f32, height as f32);
    for at in [16, 40, 56] {
        packet[at..at + 4].copy_from_slice(&width.to_le_bytes());
        packet[at + 4..at + 8].copy_from_slice(&height.to_le_bytes());
    }
    packet.extend_from_slice(&record);
    packet
}

/// One picture, as `nal::length_prefixed` makes it.
pub fn video_packet(cipher: &mut Cipher, picture: &[u8], key: bool, time: u64) -> Vec<u8> {
    let kind = if key { KEYFRAME } else { VIDEO };
    let mut packet = header(picture.len(), kind, [0, 0], time);
    packet.extend_from_slice(picture);
    cipher.apply(&mut packet[HEADER..]);
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_the_one_receivers_work_out() {
        // SHA-512 of "AirPlayStreamKey7" and sixteen zeroes, cut short.
        let (key, iv) = stream_key(&session_key(&[0; 16], None), 7);
        let by_hand = Sha512::digest([b"AirPlayStreamKey7".as_slice(), &[0; 16]].concat());
        assert_eq!(key, by_hand[..16]);
        assert_ne!(key, iv);
        assert_ne!(stream_key(&session_key(&[0; 16], Some(&[1; 32])), 7).0, key);
    }

    #[test]
    fn the_header_says_what_follows() {
        let packet = codec_packet(&[0x67, 1, 2, 3], &[0x68, 4], (1920, 1080), 0x0102);
        assert_eq!(packet[0..4], ((packet.len() - HEADER) as u32).to_le_bytes());
        assert_eq!(packet[4..8], [0x01, 0x00, 0x16, 0x01]);
        assert_eq!(packet[8..10], [0x02, 0x01]);
        assert_eq!(
            f32::from_le_bytes(packet[56..60].try_into().unwrap()),
            1920.0
        );
        assert_eq!(
            f32::from_le_bytes(packet[60..64].try_into().unwrap()),
            1080.0
        );
        assert_eq!(packet[HEADER], 1);
    }

    #[test]
    fn the_cipher_goes_on_across_packets() {
        let keys = ([1; 16], [2; 16]);
        let mut sending = Cipher::new(keys);
        let first = video_packet(&mut sending, &[7; 23], true, 0);
        let second = video_packet(&mut sending, &[8; 41], false, 0);
        assert_eq!(first[4..6], [0x00, 0x10]);
        assert_eq!(second[4..6], [0x00, 0x00]);

        let mut together = [first[HEADER..].to_vec(), second[HEADER..].to_vec()].concat();
        Cipher::new(keys).apply(&mut together);
        assert_eq!(together, [vec![7; 23], vec![8; 41]].concat());
    }
}
