//! Making H.264 of pictures: on the GPU through VAAPI when the picture is
//! there already, otherwise on the CPU through libx264. What comes out is
//! cut into what a receiver wants by [`nal`].

pub mod nal;
pub mod software;
pub mod vaapi;

pub use software::{Quality, fitted};

use crate::capture::Picture;
use ffmpeg_next::ffi;

/// Tells an encoder what its pictures are: BT.709 in limited range, what
/// a big screen takes high-definition video to be when told nothing, and
/// here told outright. Both encoders make that and write it in the stream.
fn describe_colour(video: &mut ffmpeg_next::encoder::video::Video) {
    // SAFETY: the context is alive, not yet opened, and only written to
    // here while it is borrowed.
    unsafe {
        let context = video.as_mut_ptr();
        (*context).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
        (*context).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        (*context).colorspace = ffi::AVColorSpace::AVCOL_SPC_BT709;
        (*context).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
    }
}

/// One encoded picture, with start codes, as the encoder gave it.
pub struct Encoded {
    pub stream: Vec<u8>,
    pub key: bool,
    /// When the picture was encoded, as [`crate::airplay::ntp::frame_time`].
    pub time: u64,
}

/// Either encoder, as suits where the first picture is.
pub enum Encoder {
    Cpu(software::Encoder),
    Gpu(vaapi::Encoder),
}

impl Encoder {
    /// An encoder of this size for pictures like this one.
    pub fn new(picture: &Picture, size: (u32, u32), quality: Quality) -> Result<Self, String> {
        Ok(match picture.gpu {
            Some(_) => Self::Gpu(vaapi::Encoder::new(picture, size, quality)?),
            None => Self::Cpu(software::Encoder::new(size, quality)?),
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Cpu(_) => "libx264",
            Self::Gpu(_) => "h264_vaapi",
        }
    }

    /// Has the next frame be one a receiver can start from.
    pub fn want_key(&mut self) {
        match self {
            Self::Cpu(encoder) => encoder.want_key(),
            Self::Gpu(encoder) => encoder.want_key(),
        }
    }

    /// Takes in a new picture. Nothing is encoded until [`Self::encode`].
    pub fn update(&mut self, picture: &Picture) -> Result<(), String> {
        match self {
            Self::Cpu(encoder) => encoder.update(picture),
            Self::Gpu(encoder) => encoder.update(picture),
        }
    }

    /// Encodes what the last picture left, again if nothing came since.
    pub fn encode(&mut self, time: u64) -> Result<Option<Encoded>, String> {
        match self {
            Self::Cpu(encoder) => encoder.encode(time),
            Self::Gpu(encoder) => encoder.encode(time),
        }
    }
}
