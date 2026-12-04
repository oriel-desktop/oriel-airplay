//! The encoder on the CPU: libx264, told to hold nothing back. Its size is decided
//! once and does not change; a screen that changes size is fitted into
//! it, so that the receiver never has to start over.

use ffmpeg_next as ffmpeg;
use ffmpeg_next::codec::Id;
use ffmpeg_next::ffi;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::picture::Type;
use ffmpeg_next::software::scaling::{self, Flags};
use ffmpeg_next::util::frame::video::Video;
use ffmpeg_next::{Dictionary, Packet, Rational, encoder};

use super::Encoded;
use crate::capture::Picture;

/// Ticks of the clock pictures are numbered by.
const TICKS: i32 = 90_000;
/// Seconds between key frames, which is how long a receiver that lost
/// something shows it wrong.
const KEY_EVERY: u32 = 2;

/// What is asked of the encoder.
#[derive(Clone, Copy, Debug)]
pub struct Quality {
    pub fps: u32,
    pub bitrate: u32,
    pub max_height: u32,
    /// The GPU may be used, where it can be.
    pub hardware: bool,
}

/// The size to encode a screen at: as it is if it fits, kept in shape,
/// and even, as 4:2:0 wants.
pub fn fitted((width, height): (u32, u32), max_height: u32) -> (u32, u32) {
    let scale = |side: u32| match height > max_height {
        true => (u64::from(side) * u64::from(max_height) / u64::from(height)) as u32,
        false => side,
    };
    (scale(width).max(2) & !1, scale(height).max(2) & !1)
}

/// Where a picture goes in a frame: as large as fits, in the middle.
pub(super) fn placed(
    (width, height): (u32, u32),
    (into_w, into_h): (u32, u32),
) -> (u32, u32, u32, u32) {
    let across = u64::from(into_w) * u64::from(height);
    let down = u64::from(into_h) * u64::from(width);
    let (w, h) = match across <= down {
        true => (into_w, (across / u64::from(width.max(1))) as u32),
        false => ((down / u64::from(height.max(1))) as u32, into_h),
    };
    let (w, h) = (w.clamp(2, into_w) & !1, h.clamp(2, into_h) & !1);
    (((into_w - w) / 2) & !1, ((into_h - h) / 2) & !1, w, h)
}

/// How a screen of some size is brought to the size encoded.
struct Fitter {
    from: (u32, u32),
    scaler: scaling::Context,
    /// What it scales to, and where that goes.
    scaled: Video,
    at: (u32, u32),
}

impl Fitter {
    fn new(from: (u32, u32), into: (u32, u32)) -> Result<Self, String> {
        let (x, y, width, height) = placed(from, into);
        let mut scaler = scaling::Context::get(
            Pixel::BGRZ,
            from.0,
            from.1,
            Pixel::YUV420P,
            width,
            height,
            Flags::FAST_BILINEAR,
        )
        .map_err(|error| format!("scaling: {error}"))?;
        // SAFETY: the context is alive, and the tables are FFmpeg's own and
        // only read. The call leaves it as it was but for the matrix.
        let code = unsafe {
            let bt709 = ffi::sws_getCoefficients(ffi::SWS_CS_ITU709);
            let unit = 1 << 16;
            ffi::sws_setColorspaceDetails(scaler.as_mut_ptr(), bt709, 1, bt709, 0, 0, unit, unit)
        };
        if code < 0 {
            return Err("scaling: this colour matrix cannot be had".to_owned());
        }
        Ok(Self {
            from,
            scaler,
            scaled: Video::new(Pixel::YUV420P, width, height),
            at: (x, y),
        })
    }

    /// Writes a picture into `frame`, which was black.
    fn fit(&mut self, picture: &Picture, frame: &mut Video) -> Result<(), String> {
        let mut source = Video::new(Pixel::BGRZ, picture.width, picture.height);
        let stride = source.stride(0);
        let row = picture.width as usize * 4;
        let rows = source.data_mut(0).chunks_mut(stride);
        let height = picture.height as usize;
        for (to, from) in rows
            .zip(picture.bytes.chunks(picture.stride as usize))
            .take(height)
        {
            to[..row].copy_from_slice(&from[..row]);
        }
        self.scaler
            .run(&source, &mut self.scaled)
            .map_err(|error| format!("scaling: {error}"))?;
        for plane in 0..3 {
            let shift = usize::from(plane > 0);
            let x = self.at.0 as usize >> shift;
            let y = self.at.1 as usize >> shift;
            let (from_stride, to_stride) = (self.scaled.stride(plane), frame.stride(plane));
            let width = self.scaled.plane_width(plane) as usize;
            let height = self.scaled.plane_height(plane) as usize;
            let from = self.scaled.data(plane);
            let to = frame.data_mut(plane);
            for row in 0..height {
                let start = row * from_stride;
                let at = (row + y) * to_stride + x;
                to[at..at + width].copy_from_slice(&from[start..start + width]);
            }
        }
        Ok(())
    }
}

pub struct Encoder {
    encoder: encoder::Video,
    size: (u32, u32),
    frame: Video,
    fitter: Option<Fitter>,
    /// A key frame is wanted next, whatever is due.
    key: bool,
    next_pts: i64,
    tick: i64,
}

fn blacken(frame: &mut Video) {
    frame.data_mut(0).fill(16);
    frame.data_mut(1).fill(128);
    frame.data_mut(2).fill(128);
}

impl Encoder {
    pub fn new((width, height): (u32, u32), quality: Quality) -> Result<Self, String> {
        let failed = |error: ffmpeg::Error| format!("the encoder: {error}");
        ffmpeg::init().map_err(failed)?;
        ffmpeg::util::log::set_level(ffmpeg::util::log::Level::Error);
        let codec = encoder::find_by_name("libx264")
            .or_else(|| encoder::find(Id::H264))
            .ok_or("FFmpeg has no H.264 encoder")?;
        let context = ffmpeg::codec::context::Context::new_with_codec(codec);
        let mut video = context.encoder().video().map_err(failed)?;
        video.set_width(width);
        video.set_height(height);
        video.set_format(Pixel::YUV420P);
        video.set_time_base(Rational::new(1, TICKS));
        video.set_frame_rate(Some(Rational::new(quality.fps as i32, 1)));
        video.set_bit_rate(quality.bitrate as usize);
        video.set_max_b_frames(0);
        video.set_gop(quality.fps * KEY_EVERY);
        super::describe_colour(&mut video);

        let mut options = Dictionary::new();
        options.set("preset", "ultrafast");
        options.set("tune", "zerolatency");
        options.set("profile", "main");
        options.set("forced-idr", "1");
        // About a third of a second may pile up, so that a whole screen
        // changing does not take seconds to get through.
        let kilobits = quality.bitrate / 1000;
        let limits = format!("vbv-maxrate={kilobits}:vbv-bufsize={}", kilobits / 3);
        options.set("x264-params", &limits);
        let encoder = video.open_as_with(codec, options).map_err(failed)?;

        let mut frame = Video::new(Pixel::YUV420P, width, height);
        blacken(&mut frame);
        Ok(Self {
            encoder,
            size: (width, height),
            frame,
            fitter: None,
            key: true,
            next_pts: 0,
            tick: i64::from(TICKS) / i64::from(quality.fps),
        })
    }

    /// Has the next frame be one a receiver can start from.
    pub fn want_key(&mut self) {
        self.key = true;
    }

    /// Takes in a new picture. Nothing is encoded until [`Self::encode`].
    pub fn update(&mut self, picture: &Picture) -> Result<(), String> {
        let from = (picture.width, picture.height);
        if self
            .fitter
            .as_ref()
            .is_none_or(|fitter| fitter.from != from)
        {
            blacken(&mut self.frame);
            self.fitter = Some(Fitter::new(from, self.size)?);
        }
        let fitter = self.fitter.as_mut().expect("it was just made");
        fitter.fit(picture, &mut self.frame)
    }

    /// Encodes what the last picture left, again if nothing came since.
    pub fn encode(&mut self, time: u64) -> Result<Option<Encoded>, String> {
        let failed = |error: ffmpeg::Error| format!("encoding: {error}");
        self.frame.set_pts(Some(self.next_pts));
        self.next_pts += self.tick;
        self.frame
            .set_kind(if self.key { Type::I } else { Type::None });
        self.key = false;
        self.encoder.send_frame(&self.frame).map_err(failed)?;
        let mut packet = Packet::empty();
        match self.encoder.receive_packet(&mut packet) {
            Ok(()) => Ok(packet.data().map(|data| Encoded {
                stream: data.to_vec(),
                key: packet.is_key(),
                time,
            })),
            Err(ffmpeg::Error::Other {
                errno: ffmpeg::error::EAGAIN,
            }) => Ok(None),
            Err(error) => Err(failed(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::nal;

    #[test]
    fn sizes_keep_their_shape_and_are_even() {
        assert_eq!(fitted((3840, 2160), 1080), (1920, 1080));
        assert_eq!(fitted((1920, 1080), 1080), (1920, 1080));
        assert_eq!(fitted((1281, 721), 1080), (1280, 720));
        assert_eq!(fitted((2560, 1600), 1080), (1728, 1080));
    }

    #[test]
    fn what_does_not_fit_gets_borders() {
        assert_eq!(placed((1920, 1080), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(placed((1600, 1200), (1920, 1080)), (240, 0, 1440, 1080));
        assert_eq!(placed((1920, 800), (1920, 1080)), (0, 140, 1920, 800));
    }

    fn picture(width: u32, height: u32, shade: u8) -> Picture {
        Picture {
            width,
            height,
            stride: width * 4,
            bytes: vec![shade; (width * height * 4) as usize],
            gpu: None,
        }
    }

    #[test]
    fn frames_come_out_as_a_receiver_wants_them() {
        let quality = Quality {
            fps: 30,
            bitrate: 2_000_000,
            max_height: 480,
            hardware: false,
        };
        let mut encoder = Encoder::new((640, 360), quality).unwrap();
        encoder.update(&picture(1280, 720, 200)).unwrap();
        let first = encoder.encode(1).unwrap().expect("it holds nothing back");
        assert!(first.key);
        let units = nal::units(&first.stream);
        assert!(nal::parameters(&units).is_some());
        assert!(!nal::length_prefixed(&units).is_empty());

        // The same picture again, and one of another size.
        let second = encoder.encode(2).unwrap().unwrap();
        assert!(!second.key);
        encoder.update(&picture(800, 800, 50)).unwrap();
        encoder.want_key();
        assert!(encoder.encode(3).unwrap().unwrap().key);
    }
}
