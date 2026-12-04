//! The encoder on the GPU. The compositor draws a screen into a buffer of
//! ours; this has VAAPI take that buffer as it is, scale it and turn it
//! into NV12 there, and encode that. No picture comes to the CPU.
//!
//! `ffmpeg-next` knows nothing of hardware frames, so this is where the
//! crate is left for FFmpeg itself, and the only unsafe code there is
//! around encoding.

use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::os::fd::AsRawFd;
use std::ptr::null_mut;
use std::sync::Arc;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::ffi;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::picture::Type;
use ffmpeg_next::util::frame::video::Video;
use ffmpeg_next::{Dictionary, Packet, Rational, encoder, filter};

use super::Encoded;
use super::software::{Quality, placed};
use crate::capture::{GpuBuffer, Picture};

const TICKS: i32 = 90_000;
const KEY_EVERY: u32 = 2;
/// `XR24`, as DRM calls what is in the buffers.
const XRGB: u32 = u32::from_le_bytes(*b"XR24");

fn averror(what: &str, code: i32) -> String {
    format!("{what}: {}", ffmpeg::Error::from(code))
}

/// A reference to something of FFmpeg's, given back when this goes.
struct Reference(*mut ffi::AVBufferRef);

impl Drop for Reference {
    fn drop(&mut self) {
        // SAFETY: this holds one reference, which is not used after this.
        unsafe { ffi::av_buffer_unref(&mut self.0) };
    }
}

/// The first render node there is, since nothing says which of them the
/// compositor uses; a machine with two GPUs may need `LIBVA` to tell.
fn open_device() -> Result<Reference, String> {
    let node = std::fs::read_dir("/dev/dri").map_err(|error| error.to_string())?;
    let mut nodes: Vec<_> = node
        .filter_map(Result::ok)
        .map(|node| node.path())
        .collect();
    nodes.sort();
    let node = nodes
        .iter()
        .find(|node| node.to_string_lossy().contains("renderD"))
        .ok_or("there is no render node")?;
    let node =
        CString::new(node.to_string_lossy().as_bytes()).map_err(|error| error.to_string())?;
    let mut device = null_mut();
    // SAFETY: the out-pointer and the string live through the call.
    let code = unsafe {
        ffi::av_hwdevice_ctx_create(
            &mut device,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            node.as_ptr(),
            null_mut(),
            0,
        )
    };
    match code {
        0 => Ok(Reference(device)),
        code => Err(averror("opening VAAPI", code)),
    }
}

/// A description of surfaces of the screen's size, to take buffers in as.
fn surfaces(device: &Reference, (width, height): (u32, u32)) -> Result<Reference, String> {
    // SAFETY: a new context, filled in before it is initialised; on an
    // error it is given back by `Reference`.
    unsafe {
        let frames = Reference(ffi::av_hwframe_ctx_alloc(device.0));
        if frames.0.is_null() {
            return Err("out of memory".to_owned());
        }
        let context = (*frames.0).data.cast::<ffi::AVHWFramesContext>();
        (*context).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        (*context).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_BGR0;
        (*context).width = width as i32;
        (*context).height = height as i32;
        match ffi::av_hwframe_ctx_init(frames.0) {
            0 => Ok(frames),
            code => Err(averror("making surfaces", code)),
        }
    }
}

/// Has VAAPI take a buffer as a surface.
fn import(buffer: &GpuBuffer, frames: &Reference, size: (u32, u32)) -> Result<Video, String> {
    // SAFETY: the description is written within the buffer allocated for
    // it, which the frame then owns. FFmpeg opens the descriptor while
    // mapping and holds on to what it opened, so `buffer` need not outlive
    // this; the caller keeps it anyway, for the compositor's use.
    unsafe {
        let length = size_of::<ffi::AVDRMFrameDescriptor>();
        let holder = ffi::av_buffer_allocz(length);
        if holder.is_null() {
            return Err("out of memory".to_owned());
        }
        let description = (*holder).data.cast::<ffi::AVDRMFrameDescriptor>();
        (*description).nb_objects = 1;
        (*description).objects[0].fd = buffer.fd.as_raw_fd();
        (*description).objects[0].size = buffer.length as usize;
        (*description).objects[0].format_modifier = 0;
        (*description).nb_layers = 1;
        let layer = &mut (*description).layers[0];
        layer.format = XRGB;
        layer.nb_planes = 1;
        layer.planes[0].object_index = 0;
        layer.planes[0].offset = buffer.offset as isize;
        layer.planes[0].pitch = buffer.stride as isize;

        let mut source = Video::empty();
        let raw = source.as_mut_ptr();
        (*raw).format = ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
        (*raw).width = size.0 as i32;
        (*raw).height = size.1 as i32;
        (*raw).data[0] = description.cast();
        (*raw).buf[0] = holder;

        let mut mapped = Video::empty();
        let target = mapped.as_mut_ptr();
        (*target).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
        (*target).hw_frames_ctx = ffi::av_buffer_ref(frames.0);
        let read = ffi::AV_HWFRAME_MAP_READ as i32;
        match ffi::av_hwframe_map(target, raw, read) {
            0 => Ok(mapped),
            code => Err(averror("taking in a buffer", code)),
        }
    }
}

/// What scales a surface of the screen into a frame to encode.
fn graph(from: (u32, u32), into: (u32, u32), frames: &Reference) -> Result<filter::Graph, String> {
    let failed = |error: ffmpeg::Error| format!("the scaler: {error}");
    let mut graph = filter::Graph::new();
    let source = filter::find("buffer").ok_or("FFmpeg has no buffer filter")?;
    let sink = filter::find("buffersink").ok_or("FFmpeg has no buffersink filter")?;
    // SAFETY: the filter belongs to the graph. It has to hear of the
    // surfaces before it starts, which `Graph::add` gives no moment for;
    // the parameters are read by the call, which takes a reference of its
    // own to the surfaces.
    unsafe {
        let name = c"in";
        let input =
            ffi::avfilter_graph_alloc_filter(graph.as_mut_ptr(), source.as_ptr(), name.as_ptr());
        let parameters = ffi::av_buffersrc_parameters_alloc();
        if input.is_null() || parameters.is_null() {
            return Err("out of memory".to_owned());
        }
        (*parameters).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
        (*parameters).width = from.0 as i32;
        (*parameters).height = from.1 as i32;
        (*parameters).time_base = ffi::AVRational { num: 1, den: TICKS };
        (*parameters).hw_frames_ctx = frames.0;
        let code = ffi::av_buffersrc_parameters_set(input, parameters);
        ffi::av_free(parameters.cast::<c_void>());
        if code < 0 {
            return Err(averror("the scaler", code));
        }
        let code = ffi::avfilter_init_str(input, std::ptr::null());
        if code < 0 {
            return Err(averror("the scaler", code));
        }
    }
    graph.add(&sink, "out", "").map_err(failed)?;
    let (x, y, width, height) = placed(from, into);
    let scale = format!(
        "scale_vaapi=w={width}:h={height}:format=nv12:out_color_matrix=bt709:out_range=limited"
    );
    let chain = match (width, height) == into {
        true => scale,
        false => format!("{scale},pad_vaapi=w={}:h={}:x={x}:y={y}", into.0, into.1),
    };
    graph
        .output("in", 0)
        .and_then(|parser| parser.input("out", 0))
        .and_then(|parser| parser.parse(&chain))
        .map_err(failed)?;
    graph.validate().map_err(failed)?;
    Ok(graph)
}

pub struct Encoder {
    encoder: encoder::Video,
    size: (u32, u32),
    device: Reference,
    /// What takes in surfaces of the size the screen has now.
    frames: Reference,
    graph: filter::Graph,
    from: (u32, u32),
    /// The buffers seen so far, as surfaces, by their ids.
    known: HashMap<u64, Video>,
    /// The last one to come in. Holding on to it keeps the compositor
    /// from drawing into it while it may yet be encoded again.
    current: Option<Arc<GpuBuffer>>,
    key: bool,
    next_pts: i64,
    tick: i64,
}

impl Encoder {
    pub fn new(picture: &Picture, size: (u32, u32), quality: Quality) -> Result<Self, String> {
        let failed = |error: ffmpeg::Error| format!("the encoder: {error}");
        ffmpeg::init().map_err(failed)?;
        ffmpeg::util::log::set_level(ffmpeg::util::log::Level::Error);
        let codec = encoder::find_by_name("h264_vaapi").ok_or("FFmpeg has no h264_vaapi")?;
        let device = open_device()?;
        let from = (picture.width, picture.height);
        let frames = surfaces(&device, from)?;
        let mut graph = graph(from, size, &frames)?;

        let context = ffmpeg::codec::context::Context::new_with_codec(codec);
        let mut video = context.encoder().video().map_err(failed)?;
        video.set_width(size.0);
        video.set_height(size.1);
        video.set_format(Pixel::VAAPI);
        video.set_time_base(Rational::new(1, TICKS));
        video.set_frame_rate(Some(Rational::new(quality.fps as i32, 1)));
        video.set_bit_rate(quality.bitrate as usize);
        video.set_max_bit_rate(quality.bitrate as usize);
        video.set_max_b_frames(0);
        video.set_gop(quality.fps * KEY_EVERY);
        super::describe_colour(&mut video);
        // SAFETY: the sink was configured by `validate`; what it answers is
        // borrowed, and the context takes a reference of its own.
        unsafe {
            let mut sink = graph.get("out").ok_or("the scaler has no end")?;
            let surfaces = ffi::av_buffersink_get_hw_frames_ctx(sink.as_mut_ptr());
            (*video.as_mut_ptr()).hw_frames_ctx = ffi::av_buffer_ref(surfaces);
        }
        let mut options = Dictionary::new();
        options.set("profile", "main");
        options.set("rc_mode", "CBR");
        // One at a time: nothing is held back to be encoded together.
        options.set("async_depth", "1");
        // Receivers want slices, and the description of the stream.
        options.set("aud", "0");
        options.set("sei", "0");
        let encoder = video.open_as_with(codec, options).map_err(failed)?;

        let mut encoder = Self {
            encoder,
            size,
            device,
            frames,
            graph,
            from,
            known: HashMap::new(),
            current: None,
            key: true,
            next_pts: 0,
            tick: i64::from(TICKS) / i64::from(quality.fps),
        };
        encoder.update(picture)?;
        Ok(encoder)
    }

    pub fn want_key(&mut self) {
        self.key = true;
    }

    /// Takes in a new picture. It is read when it is encoded.
    pub fn update(&mut self, picture: &Picture) -> Result<(), String> {
        let buffer = picture.gpu.as_ref().ok_or("a picture not on the GPU")?;
        let from = (picture.width, picture.height);
        if from != self.from {
            self.known.clear();
            self.frames = surfaces(&self.device, from)?;
            self.graph = graph(from, self.size, &self.frames)?;
            self.from = from;
        }
        if !self.known.contains_key(&buffer.id) {
            let surface = import(buffer, &self.frames, from)?;
            self.known.insert(buffer.id, surface);
        }
        self.current = Some(buffer.clone());
        Ok(())
    }

    pub fn encode(&mut self, time: u64) -> Result<Option<Encoded>, String> {
        let failed = |error: ffmpeg::Error| format!("encoding: {error}");
        let current = self.current.as_ref().ok_or("no picture yet")?;
        let surface = self.known.get(&current.id).ok_or("no picture yet")?;
        let mut source = self.graph.get("in").ok_or("the scaler has no start")?;
        // SAFETY: both are alive, and with this flag the filter takes a
        // reference of its own and leaves the surface as it is, to be
        // used again. The crate's `add` would empty it.
        let code = unsafe {
            let keep = ffi::AV_BUFFERSRC_FLAG_KEEP_REF as i32;
            ffi::av_buffersrc_add_frame_flags(
                source.as_mut_ptr(),
                surface.as_ptr().cast_mut(),
                keep,
            )
        };
        if code < 0 {
            return Err(averror("scaling", code));
        }
        let mut frame = Video::empty();
        let mut sink = self.graph.get("out").ok_or("the scaler has no end")?;
        sink.sink().frame(&mut frame).map_err(failed)?;
        frame.set_pts(Some(self.next_pts));
        self.next_pts += self.tick;
        frame.set_kind(if self.key { Type::I } else { Type::None });
        self.key = false;
        self.encoder.send_frame(&frame).map_err(failed)?;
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

    /// A screen of another shape is scaled and given borders, which only
    /// VAAPI can say it does. Without VAAPI there is nothing to try.
    #[test]
    fn what_does_not_fit_gets_borders_on_the_gpu_too() {
        ffmpeg::init().unwrap();
        let Ok(device) = open_device() else {
            return;
        };
        let from = (800, 800);
        let into = (640, 360);
        let frames = surfaces(&device, from).unwrap();
        let mut graph = graph(from, into, &frames).unwrap();

        let mut surface = Video::empty();
        // SAFETY: the frame is empty, and the surfaces outlive it.
        let code = unsafe { ffi::av_hwframe_get_buffer(frames.0, surface.as_mut_ptr(), 0) };
        assert_eq!(code, 0);
        surface.set_pts(Some(0));
        graph.get("in").unwrap().source().add(&surface).unwrap();
        let mut out = Video::empty();
        graph.get("out").unwrap().sink().frame(&mut out).unwrap();
        assert_eq!((out.width(), out.height()), into);
    }
}
