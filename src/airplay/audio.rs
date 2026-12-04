//! The sound of a mirroring session: RTP over UDP, one frame of sound to
//! each datagram, encrypted, with a second socket beside it on which the
//! sender says what time the sound is and the receiver asks for what it
//! lost.

use std::collections::VecDeque;

use aes::Aes128;
use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::NoPadding};

/// How the sound is put, each at 44.1 kHz, 16 bits, two channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Alac,
    AacEld,
}

impl Codec {
    /// What `SETUP` says of it in `ct`.
    pub fn kind(self) -> u64 {
        match self {
            Self::Alac => 2,
            Self::AacEld => 8,
        }
    }

    /// What `SETUP` says of it in `audioFormat`.
    pub fn format(self) -> u64 {
        match self {
            Self::Alac => 0x40000,
            Self::AacEld => 0x100_0000,
        }
    }

    /// How many samples of each channel go in one packet.
    pub fn frame(self) -> usize {
        match self {
            Self::Alac => 352,
            Self::AacEld => 480,
        }
    }
}

/// How many packets are kept to send again.
const KEPT: usize = 512;
/// How far behind what is sent the playing is, in samples: about 85 ms,
/// room for the network to be late without being heard. The picture
/// is stamped ahead by as much, so that the two come out together.
pub const LATENCY: u32 = 3750;
const RTP_HEADER: usize = 12;

/// Lays bits one after another, the highest first.
struct Bits {
    bytes: Vec<u8>,
    filled: u32,
}

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        for bit in (0..count).rev() {
            if self.filled == 0 {
                self.bytes.push(0);
            }
            let last = self.bytes.last_mut().expect("one was just pushed");
            *last |= (((value >> bit) & 1) as u8) << (7 - self.filled);
            self.filled = (self.filled + 1) % 8;
        }
    }
}

/// An ALAC frame that is not compressed, which every decoder has to take:
/// two channels of samples as they are, after a header of 23 bits. It
/// spares an encoder, and on a local network the rate is no matter.
pub fn alac_frame(pcm: &[u8]) -> Vec<u8> {
    let mut bits = Bits {
        bytes: Vec::with_capacity(pcm.len() + 4),
        filled: 0,
    };
    bits.put(1, 3); // A pair of channels
    bits.put(0, 4); // The first such
    bits.put(0, 12); // Unused
    bits.put(0, 1); // As long as frames are said to be
    bits.put(0, 2); // No extra bits
    bits.put(1, 1); // Not compressed
    for sample in pcm.chunks_exact(2) {
        bits.put(u32::from(u16::from_le_bytes([sample[0], sample[1]])), 16);
    }
    bits.put(7, 3); // The end
    bits.bytes
}

/// Encrypts what fills whole blocks, starting over for every packet. What
/// is left at the end stays as it was.
fn encrypt(payload: &mut [u8], key: &[u8; 16], iv: &[u8; 16]) {
    let whole = payload.len() / 16 * 16;
    let encryptor = cbc::Encryptor::<Aes128>::new(key.into(), iv.into());
    encryptor
        .encrypt_padded_mut::<NoPadding>(&mut payload[..whole], whole)
        .expect("it is whole blocks");
}

/// The state of the stream.
pub struct Stream {
    key: [u8; 16],
    iv: [u8; 16],
    sequence: u16,
    /// Samples of each channel in a packet.
    frame: u32,
    /// The time of the next packet, in samples.
    time: u32,
    first_sync: bool,
    kept: VecDeque<(u16, Vec<u8>)>,
}

impl Stream {
    pub fn new(key: [u8; 16], iv: [u8; 16], codec: Codec) -> Self {
        Self {
            key,
            iv,
            sequence: 0,
            frame: codec.frame() as u32,
            time: 0,
            first_sync: true,
            kept: VecDeque::with_capacity(KEPT),
        }
    }

    /// The packet of a frame of sound, as the codec put it.
    pub fn packet(&mut self, frame: &[u8]) -> Vec<u8> {
        let mut packet = Vec::with_capacity(RTP_HEADER + frame.len());
        packet.extend_from_slice(&[0x80, 0x60]);
        packet.extend_from_slice(&self.sequence.to_be_bytes());
        packet.extend_from_slice(&self.time.to_be_bytes());
        packet.extend_from_slice(&[0; 4]);
        packet.extend_from_slice(frame);
        encrypt(&mut packet[RTP_HEADER..], &self.key, &self.iv);
        if self.kept.len() == KEPT {
            self.kept.pop_front();
        }
        self.kept.push_back((self.sequence, packet.clone()));
        self.sequence = self.sequence.wrapping_add(1);
        self.time = self.time.wrapping_add(self.frame);
        packet
    }

    /// Says which sample of the sound is to be playing at this time, which
    /// is behind the one being sent, and what that one is.
    pub fn sync(&mut self, now: u64) -> [u8; 20] {
        let mut packet = [0; 20];
        packet[0] = if self.first_sync { 0x90 } else { 0x80 };
        packet[1] = 0xd4;
        packet[3] = 0x04;
        let playing = self.time.wrapping_sub(LATENCY);
        packet[4..8].copy_from_slice(&playing.to_be_bytes());
        packet[8..16].copy_from_slice(&now.to_be_bytes());
        packet[16..20].copy_from_slice(&self.time.to_be_bytes());
        self.first_sync = false;
        packet
    }

    /// Answers a request to send packets again, with those there still
    /// are, each after four bytes of its own.
    pub fn resend(&self, request: &[u8]) -> Vec<Vec<u8>> {
        if request.len() < 8 || request[1] & 0x7f != 0x55 {
            return Vec::new();
        }
        let first = u16::from_be_bytes([request[4], request[5]]);
        let count = u16::from_be_bytes([request[6], request[7]]);
        let wanted = |sequence: u16| sequence.wrapping_sub(first) < count;
        let packets = self.kept.iter().filter(|(sequence, _)| wanted(*sequence));
        let answer = |(sequence, packet): &(u16, Vec<u8>)| {
            let mut answer = vec![0x80, 0xd6];
            answer.extend_from_slice(&sequence.to_be_bytes());
            answer.extend_from_slice(packet);
            answer
        };
        packets.map(answer).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::BlockDecryptMut;

    const FRAME: usize = 352;
    const FRAME_BYTES: usize = FRAME * 4;

    fn pcm() -> Vec<u8> {
        (0..FRAME_BYTES).map(|at| (at * 7) as u8).collect()
    }

    #[test]
    fn a_frame_is_its_samples_after_a_header() {
        let frame = alac_frame(&pcm());
        // 23 bits, the samples, and three bits to end it.
        assert_eq!(frame.len(), FRAME_BYTES + 4);
        assert_eq!(frame[..2], [0x20, 0x00]);
        assert_eq!(frame[2] & 0xfe, 0x02);
        // The first sample, big-endian, one bit into the third byte.
        let first = u16::from_le_bytes([pcm()[0], pcm()[1]]);
        let read =
            (u32::from(frame[2]) & 1) << 15 | u32::from(frame[3]) << 7 | u32::from(frame[4]) >> 1;
        assert_eq!(read, u32::from(first));
    }

    #[test]
    fn what_is_sent_can_be_read_with_the_key() {
        let (key, iv) = ([1; 16], [2; 16]);
        let mut stream = Stream::new(key, iv, Codec::Alac);
        let packet = stream.packet(&alac_frame(&pcm()));
        assert_eq!(packet[..4], [0x80, 0x60, 0, 0]);
        let mut payload = packet[RTP_HEADER..].to_vec();
        let whole = payload.len() / 16 * 16;
        cbc::Decryptor::<Aes128>::new(&key.into(), &iv.into())
            .decrypt_padded_mut::<NoPadding>(&mut payload[..whole])
            .unwrap();
        assert_eq!(payload, alac_frame(&pcm()));
    }

    #[test]
    fn packets_count_on_and_time_goes_by_the_frame() {
        let mut stream = Stream::new([0; 16], [0; 16], Codec::Alac);
        stream.packet(&alac_frame(&pcm()));
        let second = stream.packet(&alac_frame(&pcm()));
        assert_eq!(second[2..4], [0, 1]);
        assert_eq!(second[4..8], (FRAME as u32).to_be_bytes());
    }

    #[test]
    fn the_first_sync_says_it_is_the_first() {
        let mut stream = Stream::new([0; 16], [0; 16], Codec::Alac);
        stream.packet(&alac_frame(&pcm()));
        let first = stream.sync(9);
        assert_eq!(first[..2], [0x90, 0xd4]);
        // Playing is behind what was sent; at the very start, before it.
        let playing = (FRAME as u32).wrapping_sub(LATENCY);
        assert_eq!(first[4..8], playing.to_be_bytes());
        assert_eq!(first[8..16], 9u64.to_be_bytes());
        assert_eq!(first[16..20], (FRAME as u32).to_be_bytes());
        assert_eq!(stream.sync(10)[0], 0x80);
    }

    #[test]
    fn what_was_lost_is_sent_again() {
        let mut stream = Stream::new([0; 16], [0; 16], Codec::Alac);
        let sent: Vec<_> = (0..4).map(|_| stream.packet(&alac_frame(&pcm()))).collect();
        let answer = stream.resend(&[0x80, 0xd5, 0, 9, 0, 1, 0, 2]);
        assert_eq!(answer.len(), 2);
        assert_eq!(answer[0][..2], [0x80, 0xd6]);
        assert_eq!(answer[0][4..], sent[1]);
        assert_eq!(answer[1][4..], sent[2]);
        assert!(stream.resend(&[0x80, 0xd4, 0, 0, 0, 0, 0, 1]).is_empty());
    }
}
