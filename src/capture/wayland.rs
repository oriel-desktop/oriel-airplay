//! Having the compositor copy a screen into memory of ours, frame after
//! frame, through `ext-image-copy-capture-v1`.
//!
//! Each copy costs the compositor time on its one thread, so one is asked
//! for only as often as the encoder is to get pictures. And nothing comes
//! while nothing changes; what to do then is the encoder's business.
//!
//! The copy goes to one of two places. Into shared memory it has to be
//! read back from the GPU, which at 4K takes the compositor longer than a
//! frame. So where it can, the compositor draws straight into a buffer on
//! the GPU, which a hardware encoder then reads without it ever coming to
//! the CPU. If that does not work out, memory is what is left.

use std::fmt::Display;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use protocols::ext_image_capture_source_v1::client::ExtOutputImageCaptureSourceManagerV1;
use protocols::ext_image_copy_capture_v1::client::{
    Event as Captured, ExtImageCopyCaptureFrameV1, ExtImageCopyCaptureManagerV1,
    ExtImageCopyCaptureSessionV1, ext_image_copy_capture_frame_v1 as frame,
    ext_image_copy_capture_session_v1 as session,
};
use protocols::ext_image_copy_capture_v1::{
    ext_image_copy_capture_frame_v1::FailureReason, ext_image_copy_capture_manager_v1::Options,
};
use protocols::linux_dmabuf::client::ZwpLinuxDmabufV1;
use protocols::linux_dmabuf::zwp_linux_buffer_params_v1::Flags;
use protocols::wayland::client::{WlBuffer, WlOutput, WlShm, WlShmPool, wl_output};
use protocols::wayland::wl_shm::Format;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use wire::{Connection, ConnectionError, Globals, ProxyType, RawEvent};

use super::{GpuBuffer, Latest, Picture};

/// A screen, as the desktop calls it.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Output {
    pub name: String,
    pub description: String,
    pub width: i32,
    pub height: i32,
}

/// How long each picture took, for `dump` to say.
#[derive(Default)]
pub struct Timing {
    /// From asking the compositor to hearing it was done.
    pub waited: Vec<Duration>,
    /// Copying it out of the shared memory.
    pub copied: Vec<Duration>,
}

/// What a session waits for at most before looking whether to stop.
const LOOK_EVERY: Duration = Duration::from_millis(100);

fn say(what: &str, error: impl Display) -> String {
    format!("{what}: {error}")
}

/// Shared memory a picture is copied into.
struct Memory {
    pool: WlShmPool,
    buffer: WlBuffer,
    start: *mut std::ffi::c_void,
    length: usize,
    _file: OwnedFd,
}

impl Memory {
    fn new(shm: &WlShm, format: Format, (width, height): (u32, u32)) -> Result<Self, String> {
        let stride = width * 4;
        let length = (stride * height) as usize;
        let file = memfd_create("oriel-airplay", MemfdFlags::CLOEXEC)
            .map_err(|error| say("making memory", error))?;
        ftruncate(&file, length as u64).map_err(|error| say("sizing memory", error))?;
        // SAFETY: a new mapping of a file of this length, which is
        // unmapped when this is dropped and read no later than that.
        let start = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                ProtFlags::READ,
                MapFlags::SHARED,
                &file,
                0,
            )
        };
        let start = start.map_err(|error| say("mapping memory", error))?;
        let pool = shm.create_pool(file.as_fd(), length as i32);
        let (w, h, stride) = (width as i32, height as i32, stride as i32);
        let buffer = pool.create_buffer(0, w, h, stride, format);
        Ok(Self {
            pool,
            buffer,
            start,
            length,
            _file: file,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping lives as long as this; the compositor
        // writes to it only between `capture` and `ready`.
        unsafe { std::slice::from_raw_parts(self.start.cast(), self.length) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // SAFETY: mapped in `new`, and nothing borrows it past `bytes`.
        let _ = unsafe { munmap(self.start, self.length) };
    }
}

/// What buffers on the GPU are made with. They are laid out plainly,
/// row after row, which everything that may have to read them can do.
const LINEAR: u64 = 0;
/// `XR24`, the format of the picture.
const XRGB: u32 = u32::from_le_bytes(*b"XR24");
/// How many there are, so that one is free while the encoder holds on to
/// the last and another is waiting for it.
const GPU_BUFFERS: u64 = 4;

/// Numbers buffers, for as long as this runs: one that is made anew must
/// not pass for the one before it.
static NEXT_BUFFER: AtomicU64 = AtomicU64::new(0);

/// Buffers on the GPU, each known to the compositor.
struct GpuPool {
    buffers: Vec<(Arc<GpuBuffer>, WlBuffer)>,
    // Last: what the buffers were made on goes after them.
    _objects: Vec<gbm::BufferObject<()>>,
}

/// The render node of the device with the number the compositor gives.
/// That may be the number of its render node, or of its primary node
/// (`card1` rather than `renderD128`): buffers are made on the render
/// node of the same device, which is found beside it in sysfs.
fn render_node(device: &[u8]) -> Option<PathBuf> {
    let wanted = u64::from_ne_bytes(device.try_into().ok()?);
    let (major, minor) = (rustix::fs::major(wanted), rustix::fs::minor(wanted));
    let drm = PathBuf::from(format!("/sys/dev/char/{major}:{minor}/device/drm"));
    let nodes = std::fs::read_dir(drm).ok()?;
    let node = nodes
        .filter_map(Result::ok)
        .map(|node| node.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("renderD"))?;
    Some(Path::new("/dev/dri").join(node))
}

impl GpuPool {
    fn new(
        node: &Path,
        dmabuf: &ZwpLinuxDmabufV1,
        (width, height): (u32, u32),
    ) -> Result<Self, String> {
        let file = File::options().read(true).write(true).open(node);
        let file = file.map_err(|error| say("opening the GPU", error))?;
        let device = gbm::Device::new(file).map_err(|error| say("opening the GPU", error))?;
        let (mut buffers, mut objects) = (Vec::new(), Vec::new());
        let usage = gbm::BufferObjectFlags::RENDERING | gbm::BufferObjectFlags::LINEAR;
        for _ in 0..GPU_BUFFERS {
            let object = device
                .create_buffer_object::<()>(width, height, gbm::Format::Xrgb8888, usage)
                .map_err(|error| say("making a buffer", error))?;
            let fd = object
                .fd()
                .map_err(|error| say("sharing a buffer", error))?;
            let (stride, offset) = (object.stride(), object.offset(0));
            let wayland = dmabuf.create_params();
            let high = (LINEAR >> 32) as u32;
            let low = LINEAR as u32;
            wayland.add(fd.as_fd(), 0, offset, stride, high, low);
            let (w, h) = (width as i32, height as i32);
            let buffer = wayland.create_immed(w, h, XRGB, Flags::default());
            wayland.destroy();
            let length = u64::from(stride) * u64::from(height);
            let shared = GpuBuffer {
                id: NEXT_BUFFER.fetch_add(1, Ordering::Relaxed),
                fd,
                stride,
                offset,
                length,
            };
            buffers.push((Arc::new(shared), buffer));
            objects.push(object);
        }
        Ok(Self {
            buffers,
            _objects: objects,
        })
    }

    /// A buffer nobody else holds on to, and so that may be drawn into.
    fn free(&self) -> Option<&(Arc<GpuBuffer>, WlBuffer)> {
        let mut buffers = self.buffers.iter();
        buffers.find(|(shared, _)| Arc::strong_count(shared) == 1)
    }
}

impl Drop for GpuPool {
    fn drop(&mut self) {
        for (_, buffer) in &self.buffers {
            buffer.destroy();
        }
    }
}

/// Everything a session is told.
struct Capture {
    shm: WlShm,
    session: ExtImageCopyCaptureSessionV1,
    latest: Arc<Latest>,
    spare: Picture,
    /// What the compositor last said buffers have to be like.
    format: Option<Format>,
    size: (u32, u32),
    /// `done` came, and memory has to be made to fit.
    told: bool,
    memory: Option<Memory>,
    /// What to make buffers on the GPU with, if it can be done.
    dmabuf: Option<ZwpLinuxDmabufV1>,
    device: Option<PathBuf>,
    linear: bool,
    pool: Option<GpuPool>,
    /// The encoder cannot read those; set from its thread.
    no_gpu: Arc<AtomicBool>,
    /// The one being drawn into.
    drawn: Option<Arc<GpuBuffer>>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    /// Why it is over, once it is.
    ended: Option<String>,
    /// When the frame under way was asked for.
    asked: Instant,
    timing: Option<Arc<Mutex<Timing>>>,
}

impl Capture {
    /// Makes what is to be copied into, as the compositor last said.
    fn prepare(&mut self) -> Result<(), String> {
        self.told = false;
        self.pool = None;
        self.memory = None;
        let usable = !self.no_gpu.load(Ordering::Relaxed) && self.linear;
        if let (Some(dmabuf), Some(device), true) = (&self.dmabuf, &self.device, usable) {
            match GpuPool::new(device, dmabuf, self.size) {
                Ok(pool) => {
                    self.pool = Some(pool);
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("oriel-airplay: going without the GPU: {error}");
                }
            }
        }
        let format = self.format.ok_or("the compositor offers no format")?;
        self.memory = Some(Memory::new(&self.shm, format, self.size)?);
        Ok(())
    }

    fn ask(&mut self) -> Result<(), String> {
        // The encoder found it cannot use what the GPU gives.
        if self.pool.is_some() && self.no_gpu.load(Ordering::Relaxed) {
            self.told = true;
        }
        if self.told {
            self.prepare()?;
        }
        let buffer = match (&self.pool, &self.memory) {
            (Some(pool), _) => {
                let Some((shared, buffer)) = pool.free() else {
                    return Ok(());
                };
                self.drawn = Some(shared.clone());
                buffer
            }
            (None, Some(memory)) => &memory.buffer,
            (None, None) => return Ok(()),
        };
        let frame = self.session.create_frame();
        frame.attach_buffer(buffer);
        let (width, height) = self.size;
        frame.damage_buffer(0, 0, width as i32, height as i32);
        frame.capture();
        self.asked = Instant::now();
        self.frame = Some(frame);
        Ok(())
    }

    fn arrived(&mut self) {
        let waited = self.asked.elapsed();
        let start = Instant::now();
        let (width, height) = self.size;
        let drawn = self.drawn.take();
        let stride = drawn.as_ref().map_or(width * 4, |buffer| buffer.stride);
        let bytes = self.memory.as_ref().filter(|_| drawn.is_none());
        let bytes = bytes.map_or(&[][..], Memory::bytes);
        self.latest.put(&mut self.spare, |picture| {
            picture.width = width;
            picture.height = height;
            picture.stride = stride;
            picture.gpu = drawn;
            picture.bytes.clear();
            picture.bytes.extend_from_slice(bytes);
        });
        // What comes back has nothing to hold on to.
        self.spare.gpu = None;
        if let Some(timing) = &self.timing {
            let mut timing = timing.lock().expect("nothing panics holding it");
            timing.waited.push(waited);
            timing.copied.push(start.elapsed());
        }
    }
    /// Goes through one thing the compositor said: of the session or the
    /// frame. The rest (the formats `wl_shm` and linux-dmabuf tell,
    /// buffers given back) is not needed.
    fn heard(&mut self, raw: &RawEvent) -> Result<(), ConnectionError> {
        match Captured::decode(raw)? {
            Some(Captured::ExtImageCopyCaptureSessionV1(_, event)) => self.told(event),
            Some(Captured::ExtImageCopyCaptureFrameV1(this, event)) => self.drawn(&this, event),
            _ => {}
        }
        Ok(())
    }

    fn told(&mut self, event: session::Event) {
        match event {
            session::Event::BufferSize { width, height } => self.size = (width, height),
            session::Event::ShmFormat { format }
                if matches!(format, Format::Xrgb8888 | Format::Argb8888) =>
            {
                self.format = Some(format);
            }
            session::Event::DmabufDevice { device } => self.device = render_node(&device),
            session::Event::DmabufFormat { format, modifiers } if format == XRGB => {
                let mut each = modifiers.chunks_exact(8);
                self.linear = each.any(|bytes| bytes == LINEAR.to_ne_bytes());
            }
            session::Event::Done => self.told = true,
            session::Event::Stopped => self.ended = Some("the screen is gone".to_owned()),
            _ => {}
        }
    }

    fn drawn(&mut self, this: &ExtImageCopyCaptureFrameV1, event: frame::Event) {
        match event {
            frame::Event::Ready => {
                self.arrived();
                self.frame = None;
                this.destroy();
            }
            frame::Event::Failed { reason } => {
                self.frame = None;
                this.destroy();
                self.drawn = None;
                match reason {
                    // Buffers that no longer fit are followed by new sizes.
                    FailureReason::BufferConstraints => {}
                    FailureReason::Stopped => {
                        self.ended = Some("the screen is gone".to_owned());
                    }
                    // The compositor could not draw into a buffer of this
                    // kind. Into memory it always can.
                    FailureReason::Unknown if self.pool.is_some() => {
                        self.no_gpu.store(true, Ordering::Relaxed);
                    }
                    FailureReason::Unknown => {
                        self.ended = Some("the compositor stopped copying".to_owned());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Connects to the compositor and asks what it offers.
fn connect() -> Result<(Connection, UnixStream, Globals), String> {
    let compositor = |error| say("the compositor", error);
    let socket = wire::connect().map_err(compositor)?;
    let connection = Connection::new();
    let globals = Globals::fetch(&connection, &socket).map_err(compositor)?;
    Ok((connection, socket, globals))
}

/// The screens there are, with what each is called and how big it is.
fn list(
    connection: &Connection,
    socket: &UnixStream,
    globals: &Globals,
) -> Result<Vec<(WlOutput, Output)>, String> {
    let bound = globals.bind_all::<WlOutput>(1..=4);
    let mut outputs: Vec<_> = bound
        .into_iter()
        .map(|(_, output)| (output, Output::default()))
        .collect();
    // Nothing but the formats of `wl_shm` and linux-dmabuf speaks
    // meanwhile, which are not needed.
    let heard = |raw: RawEvent| {
        let of = |(output, _): &&mut (WlOutput, Output)| output.proxy() == raw.proxy();
        let Some((_, output)) = outputs.iter_mut().find(of) else {
            return Ok(());
        };
        match wl_output::decode(&raw)? {
            wl_output::Event::Name { name } => output.name = name,
            wl_output::Event::Description { description } => output.description = description,
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::CURRENT) => {
                output.width = width;
                output.height = height;
            }
            _ => {}
        }
        Ok(())
    };
    connection
        .roundtrip(socket, heard)
        .map_err(|error| say("asking for the screens", error))?;
    Ok(outputs)
}

/// Asks the compositor which screens it has.
pub fn outputs() -> Result<Vec<Output>, String> {
    let (connection, socket, globals) = connect()?;
    let outputs = list(&connection, &socket, &globals)?;
    Ok(outputs.into_iter().map(|(_, output)| output).collect())
}

/// Copies a screen into `latest` at most every `interval`, until told to
/// `stop`, the screen goes, or something fails: then it says why.
pub fn run(
    name: &str,
    interval: Duration,
    latest: Arc<Latest>,
    stop: &AtomicBool,
    no_gpu: Arc<AtomicBool>,
    timing: Option<Arc<Mutex<Timing>>>,
) -> Result<(), String> {
    let (connection, socket, globals) = connect()?;
    let lacks = |what: &str| format!("the compositor has no {what}");
    let shm: WlShm = globals.bind(1..=1).ok_or_else(|| lacks("wl_shm"))?;
    let sources: ExtOutputImageCaptureSourceManagerV1 = globals
        .bind(1..=1)
        .ok_or_else(|| lacks("ext_output_image_capture_source_manager_v1"))?;
    let copier: ExtImageCopyCaptureManagerV1 = globals
        .bind(1..=1)
        .ok_or_else(|| lacks("ext_image_copy_capture_manager_v1"))?;

    // From version 3 buffers can be said to have a modifier.
    let dmabuf = globals.bind(3..=4);

    let outputs = list(&connection, &socket, &globals)?;
    let (output, _) = outputs
        .iter()
        .find(|(_, output)| output.name == name)
        .ok_or_else(|| format!("no screen is called {name}"))?;
    let source = sources.create_source(output);
    let session = copier.create_session(&source, Options::PAINT_CURSORS);

    let mut state = Capture {
        shm,
        session,
        latest,
        spare: Picture::default(),
        format: None,
        size: (0, 0),
        told: false,
        memory: None,
        dmabuf,
        device: None,
        linear: false,
        pool: None,
        no_gpu,
        drawn: None,
        frame: None,
        ended: None,
        asked: Instant::now(),
        timing,
    };
    let failed = |error: std::io::Error| say("the compositor", error);
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let lost = |error: ConnectionError| say("the compositor", error);
        while let Some(raw) = connection.next_event().map_err(lost)? {
            state.heard(&raw).map_err(lost)?;
        }
        if let Some(ended) = state.ended.take() {
            return Err(ended);
        }
        let now = Instant::now();
        if state.frame.is_none()
            && now >= next
            && (state.told || state.memory.is_some() || state.pool.is_some())
        {
            state.ask()?;
            next = now + interval;
        }
        connection.send_all(&socket).map_err(failed)?;

        let wait = match state.frame {
            Some(_) => LOOK_EVERY,
            None => next
                .saturating_duration_since(Instant::now())
                .min(LOOK_EVERY),
        };
        let timeout = Timespec::try_from(wait).expect("it is short");
        let mut fds = [PollFd::new(&socket, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => connection.read(&socket).map_err(failed)?,
            Err(error) => return Err(say("waiting", error)),
        }
    }
    Ok(())
}
