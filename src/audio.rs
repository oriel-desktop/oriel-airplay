//! Where the sound comes from: by default what the machine is playing, the
//! monitor of its default output, read through FFmpeg's `pulse` input.
//! That is PipeWire as well, whose PulseAudio server speaks for it.
//!
//! It goes out as AAC-ELD, as Apple's own senders make it, when FFmpeg can
//! (through `libfdk_aac`), and as ALAC that is not compressed otherwise.
//! Receivers that take ALAC as music may still not take it with a screen:
//! TCL's televisions make broken noise of it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::format::{Sample, sample};
use ffmpeg_next::{ChannelLayout, Dictionary, codec, encoder, format, frame};
use tokio::sync::mpsc;

use crate::airplay::audio::{Codec, alac_frame};

/// What AirPlay's sound is: 44.1 kHz, 16 bits, two channels.
pub const RATE: u32 = 44_100;
/// Bytes of one sample of both channels, little-endian.
const SAMPLE_BYTES: usize = 4;
const PACKED: Sample = Sample::I16(sample::Type::Packed);

/// Packets that may wait to be sent, about half a second's. What is later
/// than that is no use, as it would not go with the picture any more.
const QUEUE: usize = 64;

/// What to read sound from: an input FFmpeg knows, and a name for it.
#[derive(Clone, Debug)]
pub struct Source {
    pub input: String,
    pub name: String,
}

/// Sound on its way: how it is put, and the packets, one to a frame.
pub struct Sound {
    pub codec: Codec,
    pub packets: mpsc::Receiver<Vec<u8>>,
}

fn open(source: &Source, frame_bytes: usize) -> Result<format::context::Input, String> {
    let failed = |error: ffmpeg::Error| format!("{}: {error}", source.input);
    let input = ffmpeg::device::input::audio()
        .chain(ffmpeg::device::input::video())
        .find(|format| format.name() == source.input)
        .ok_or_else(|| format!("FFmpeg cannot read from {}", source.input))?;
    let mut options = Dictionary::new();
    if source.input == "pulse" {
        options.set("sample_rate", &RATE.to_string());
        options.set("channels", "2");
        // One frame's worth at a time, so that packets go out evenly
        // rather than a few at once: a TCL television loses as many as
        // four in ten of those that come together, once it is playing.
        options.set("fragment_size", &frame_bytes.to_string());
        options.set("name", "oriel-airplay");
        options.set("stream_name", "Casting");
    }
    let context = format::open_with(&source.name, &input, options).map_err(failed)?;
    Ok(context.input())
}

/// An AAC-ELD encoder, if FFmpeg has one.
fn aac_eld() -> Result<encoder::Audio, String> {
    let found = encoder::find_by_name("libfdk_aac").ok_or("FFmpeg has no libfdk_aac")?;
    let context = codec::Context::new_with_codec(found);
    let mut encoder = context
        .encoder()
        .audio()
        .map_err(|error| error.to_string())?;
    encoder.set_rate(RATE as i32);
    encoder.set_channel_layout(ChannelLayout::STEREO);
    encoder.set_format(PACKED);
    encoder.set_bit_rate(256_000);
    // Bare frames, with what says how to read them left to the receiver,
    // which knows it already.
    encoder.set_flags(codec::Flags::GLOBAL_HEADER);
    let mut options = Dictionary::new();
    options.set("profile", "aac_eld");
    options.set("frame_length", &Codec::AacEld.frame().to_string());
    let encoder = encoder.open_with(options);
    encoder.map_err(|error| format!("libfdk_aac: {error}"))
}

/// What makes packets of frames of samples.
enum Encoder {
    Alac,
    AacEld {
        encoder: encoder::Audio,
        /// Samples so far.
        time: i64,
    },
}

impl Encoder {
    fn new() -> Self {
        match aac_eld() {
            Ok(encoder) => Self::AacEld { encoder, time: 0 },
            Err(error) => {
                eprintln!("oriel-airplay: sending sound as ALAC: {error}");
                Self::Alac
            }
        }
    }

    fn codec(&self) -> Codec {
        match self {
            Self::Alac => Codec::Alac,
            Self::AacEld { .. } => Codec::AacEld,
        }
    }

    /// Hands what there is to send of a frame to `send`. An encoder may
    /// hold on to the first few.
    fn encode(&mut self, pcm: &[u8], mut send: impl FnMut(Vec<u8>)) {
        let (encoder, time) = match self {
            Self::Alac => return send(alac_frame(pcm)),
            Self::AacEld { encoder, time } => (encoder, time),
        };
        let samples = pcm.len() / SAMPLE_BYTES;
        let mut raw = frame::Audio::new(PACKED, samples, ChannelLayout::STEREO);
        raw.set_rate(RATE);
        raw.set_pts(Some(*time));
        *time += samples as i64;
        raw.data_mut(0)[..pcm.len()].copy_from_slice(pcm);
        if let Err(error) = encoder.send_frame(&raw) {
            eprintln!("oriel-airplay: sound not encoded: {error}");
            return;
        }
        let mut packet = ffmpeg::Packet::empty();
        while encoder.receive_packet(&mut packet).is_ok() {
            send(packet.data().unwrap_or_default().to_vec());
        }
    }
}

/// Starts reading, and answers how the sound is put and where its
/// packets come out. It fails at once, on this thread, when the source
/// cannot be had.
pub fn start(source: &Source, stop: Arc<AtomicBool>) -> Result<Sound, String> {
    ffmpeg::init().map_err(|error| error.to_string())?;
    ffmpeg::device::register_all();
    let mut encoder = Encoder::new();
    let codec = encoder.codec();
    let frame_bytes = codec.frame() * SAMPLE_BYTES;
    let mut input = open(source, frame_bytes)?;
    let (packets, received) = mpsc::channel(QUEUE);
    std::thread::spawn(move || {
        let mut gathered = Vec::with_capacity(frame_bytes * 8);
        for (_, packet) in input.packets() {
            if stop.load(Ordering::Relaxed) || packets.is_closed() {
                return;
            }
            gathered.extend_from_slice(packet.data().unwrap_or_default());
            let whole = gathered.len() / frame_bytes * frame_bytes;
            for frame in gathered[..whole].chunks_exact(frame_bytes) {
                // Past the queue they are dropped: the network is behind.
                encoder.encode(frame, |packet| {
                    let _ = packets.try_send(packet);
                });
            }
            gathered.drain(..whole);
        }
    });
    Ok(Sound {
        codec,
        packets: received,
    })
}
