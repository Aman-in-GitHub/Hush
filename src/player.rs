use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::{Read as _, Seek as _, SeekFrom},
    ptr, slice,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, ensure};
use gpui_kit::RenderImage;
use image::{Frame, RgbaImage};
use libmpv2_sys::*;

use crate::{
    crypto::FileReader,
    vault::{Store, Stored},
};

const PROTOCOL: &CStr = c"hush";
const ADDRESS: &str = "hush://media";
const BGR: &CStr = c"bgr0";
const RGB: &CStr = c"rgb0";
const BYTES_PER_PIXEL: usize = 4;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

const OPTIONS: [(&str, &str); 20] = [
    ("config", "no"),
    ("terminal", "no"),
    ("load-scripts", "no"),
    ("ytdl", "no"),
    ("osc", "no"),
    ("input-default-bindings", "no"),
    ("access-references", "no"),
    ("audio-file-auto", "no"),
    ("sub-auto", "no"),
    ("cover-art-auto", "no"),
    ("audio-display", "no"),
    ("save-position-on-quit", "no"),
    ("force-media-title", "Hush"),
    ("audio-client-name", "Hush"),
    ("ao", "pipewire,pulse,alsa"),
    ("audio-fallback-to-null", "yes"),
    ("demuxer-max-bytes", "64MiB"),
    ("vo", "libmpv"),
    ("hwdec", "auto-copy-safe"),
    ("keep-open", "yes"),
];

#[derive(Clone, Copy, Default)]
pub struct Playback {
    pub position: f64,
    pub duration: f64,
    pub is_loaded: bool,
    pub is_paused: bool,
    pub is_muted: bool,
    pub has_ended: bool,
    pub has_failed: bool,
    width: u32,
    height: u32,
}

impl Playback {
    pub fn video_size(&self) -> Option<(u32, u32)> {
        (self.width > 0 && self.height > 0).then_some((self.width, self.height))
    }
}

pub enum Update {
    Frame(Arc<RenderImage>),
    Playback,
}

enum Wake {
    Event,
    Frame,
    Resize(u32, u32),
    Stop,
}

pub struct Player {
    mpv: Arc<Mpv>,
    playback: Arc<Mutex<Playback>>,
    wake: Sender<Wake>,
}

impl Player {
    pub fn open(
        store: Store,
        media: Stored,
        updates: async_channel::Sender<Update>,
    ) -> Result<Self> {
        let (wake, wakes) = mpsc::channel();
        let mpv = Arc::new(Mpv::new(store, media, &[], wake.clone())?);
        let playback = Arc::new(Mutex::new(Playback::default()));
        let renderer = Renderer::new(mpv.clone(), wake.clone())?;
        mpv.command(&["loadfile", ADDRESS])?;
        thread::spawn({
            let playback = playback.clone();
            move || run(&renderer, &playback, &wakes, &updates)
        });
        Ok(Self {
            mpv,
            playback,
            wake,
        })
    }

    pub fn playback(&self) -> Playback {
        *lock(&self.playback)
    }

    pub fn toggle(&self) {
        if self.playback().has_ended {
            self.seek(0.);
            let _ = self.mpv.command(&["set", "pause", "no"]);
        } else {
            let _ = self.mpv.command(&["cycle", "pause"]);
        }
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self
            .mpv
            .command(&["seek", &seconds.to_string(), "absolute"]);
    }

    pub fn skip(&self, seconds: f64) {
        let _ = self
            .mpv
            .command(&["seek", &seconds.to_string(), "relative"]);
    }

    pub fn toggle_mute(&self) {
        let _ = self.mpv.command(&["cycle", "mute"]);
    }

    pub fn resize(&self, width: u32, height: u32) {
        let _ = self.wake.send(Wake::Resize(width, height));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.wake.send(Wake::Stop);
    }
}

fn run(
    renderer: &Renderer,
    playback: &Mutex<Playback>,
    wakes: &Receiver<Wake>,
    updates: &async_channel::Sender<Update>,
) {
    let mut size = None;
    for wake in wakes {
        let should_render = match wake {
            Wake::Stop => return,
            Wake::Resize(width, height) => size.replace((width, height)) != Some((width, height)),
            Wake::Frame => renderer.has_new_frame(),
            Wake::Event => {
                let had_size = lock(playback).video_size().is_some();
                renderer.mpv.read_events(&mut lock(playback));
                let _ = updates.try_send(Update::Playback);
                !had_size && lock(playback).video_size().is_some()
            }
        };
        if should_render
            && let Some((width, height)) = fit_video(playback, size)
            && let Some(image) = renderer.render(width, height, BGR)
        {
            let image = Arc::new(RenderImage::new([Frame::new(image)]));
            if updates.force_send(Update::Frame(image)).is_err() {
                return;
            }
        }
    }
}

fn fit_video(playback: &Mutex<Playback>, area: Option<(u32, u32)>) -> Option<(u32, u32)> {
    let (width, height) = lock(playback).video_size()?;
    let (area_width, area_height) = area?;
    let scale =
        (f64::from(area_width) / f64::from(width)).min(f64::from(area_height) / f64::from(height));
    Some((scaled(width, scale), scaled(height, scale)))
}

pub struct Probe {
    pub poster: Option<RgbaImage>,
    pub seconds: u32,
}

pub fn probe(store: Store, media: Stored, poster_size: Option<u32>) -> Result<Probe> {
    let tracks = match poster_size {
        Some(_) => ("aid", "no"),
        None => ("vid", "no"),
    };
    let options = [
        ("ao", "null"),
        ("hwdec", "no"),
        ("pause", "yes"),
        ("start", "10%"),
        tracks,
    ];
    let (wake, wakes) = mpsc::channel();
    let mpv = Arc::new(Mpv::new(store, media, &options, wake.clone())?);
    let renderer = Renderer::new(mpv.clone(), wake)?;
    mpv.command(&["loadfile", ADDRESS])?;

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut playback = Playback::default();
    let mut has_frame = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wake = wakes
            .recv_timeout(remaining)
            .map_err(|_| anyhow!("This file took too long to open"))?;
        if let Wake::Frame = wake {
            has_frame |= renderer.has_new_frame();
        }
        mpv.read_events(&mut playback);
        ensure!(!playback.has_failed, "This file could not be played");

        let poster = match (poster_size, playback.video_size()) {
            (Some(size), Some(video)) if has_frame => {
                let (width, height) = fit(video, size);
                renderer.render(width, height, RGB)
            }
            (None, _) if playback.is_loaded => None,
            _ => continue,
        };
        return Ok(Probe {
            poster,
            seconds: mpv.seconds(),
        });
    }
}

fn fit((width, height): (u32, u32), max_side: u32) -> (u32, u32) {
    let scale = (f64::from(max_side) / f64::from(width.max(height))).min(1.);
    (scaled(width, scale), scaled(height, scale))
}

fn scaled(side: u32, scale: f64) -> u32 {
    (f64::from(side) * scale).round().max(1.) as u32
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Source {
    store: Store,
    media: Stored,
}

struct Mpv {
    handle: ptr::NonNull<mpv_handle>,
    _source: Box<Source>,
    _wake: Box<Sender<Wake>>,
}

// SAFETY: libmpv allows its client API on any thread.
unsafe impl Send for Mpv {}
// SAFETY: libmpv allows concurrent calls, and one thread alone reads events.
unsafe impl Sync for Mpv {}

impl Mpv {
    fn new(
        store: Store,
        media: Stored,
        options: &[(&str, &str)],
        wake: Sender<Wake>,
    ) -> Result<Self> {
        // SAFETY: takes no arguments and returns null on failure.
        let handle = ptr::NonNull::new(unsafe { mpv_create() })
            .ok_or_else(|| anyhow!("The media player could not start"))?;
        let mpv = Self {
            handle,
            _source: Box::new(Source { store, media }),
            _wake: Box::new(wake),
        };
        for (name, value) in OPTIONS.iter().chain(options) {
            let (name, value) = (CString::new(*name)?, CString::new(*value)?);
            // SAFETY: the handle is live and both strings outlive the call.
            check(unsafe { mpv_set_option_string(mpv.raw(), name.as_ptr(), value.as_ptr()) })?;
        }
        // SAFETY: the handle is live. The source and sender are boxed, so their
        // addresses stay valid until `drop` destroys the handle.
        unsafe {
            check(mpv_initialize(mpv.raw()))?;
            check(mpv_stream_cb_add_ro(
                mpv.raw(),
                PROTOCOL.as_ptr(),
                ptr::from_ref(&*mpv._source).cast_mut().cast(),
                Some(open_stream),
            ))?;
            for property in Property::ALL {
                check(mpv_observe_property(
                    mpv.raw(),
                    property as u64,
                    property.name().as_ptr(),
                    property.format(),
                ))?;
            }
            mpv_set_wakeup_callback(
                mpv.raw(),
                Some(wake_for_event),
                ptr::from_ref(&*mpv._wake).cast_mut().cast(),
            );
        }
        Ok(mpv)
    }

    fn raw(&self) -> *mut mpv_handle {
        self.handle.as_ptr()
    }

    fn command(&self, arguments: &[&str]) -> Result<()> {
        let arguments = arguments
            .iter()
            .map(|argument| CString::new(*argument))
            .collect::<Result<Vec<_>, _>>()?;
        let mut pointers: Vec<_> = arguments
            .iter()
            .map(|argument| argument.as_ptr())
            .chain([ptr::null()])
            .collect();
        // SAFETY: the list is null-terminated and mpv copies it before returning.
        check(unsafe { mpv_command_async(self.raw(), 0, pointers.as_mut_ptr()) })
    }

    fn seconds(&self) -> u32 {
        let mut seconds = 0_f64;
        // SAFETY: the pointer matches the requested format. On failure the
        // value is left unchanged.
        unsafe {
            mpv_get_property(
                self.raw(),
                Property::Duration.name().as_ptr(),
                mpv_format_MPV_FORMAT_DOUBLE,
                ptr::from_mut(&mut seconds).cast(),
            );
        }
        seconds.round() as u32
    }

    #[allow(non_upper_case_globals)]
    fn read_events(&self, playback: &mut Playback) {
        loop {
            // SAFETY: an event stays valid until the next call, and is only
            // read before then. Its data matches the type named by its id.
            unsafe {
                let event = &*mpv_wait_event(self.raw(), 0.);
                match event.event_id {
                    mpv_event_id_MPV_EVENT_NONE => return,
                    mpv_event_id_MPV_EVENT_PROPERTY_CHANGE => {
                        let property = &*event.data.cast::<mpv_event_property>();
                        if !property.data.is_null() {
                            Property::read(event.reply_userdata, property.data, playback);
                        }
                    }
                    mpv_event_id_MPV_EVENT_FILE_LOADED => playback.is_loaded = true,
                    mpv_event_id_MPV_EVENT_END_FILE => {
                        let end = &*event.data.cast::<mpv_event_end_file>();
                        playback.has_failed |=
                            end.reason == mpv_end_file_reason_MPV_END_FILE_REASON_ERROR;
                    }
                    _ => {}
                }
            }
        }
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        // SAFETY: the handle is live and never used again. This waits until
        // mpv no longer needs the source or the sender.
        unsafe { mpv_terminate_destroy(self.raw()) }
    }
}

#[derive(Clone, Copy)]
#[repr(u64)]
enum Property {
    Position,
    Duration,
    Pause,
    Mute,
    Ended,
    Width,
    Height,
}

impl Property {
    const ALL: [Self; 7] = [
        Self::Position,
        Self::Duration,
        Self::Pause,
        Self::Mute,
        Self::Ended,
        Self::Width,
        Self::Height,
    ];

    fn name(self) -> &'static CStr {
        match self {
            Self::Position => c"time-pos",
            Self::Duration => c"duration",
            Self::Pause => c"pause",
            Self::Mute => c"mute",
            Self::Ended => c"eof-reached",
            Self::Width => c"dwidth",
            Self::Height => c"dheight",
        }
    }

    fn format(self) -> mpv_format {
        match self {
            Self::Position | Self::Duration => mpv_format_MPV_FORMAT_DOUBLE,
            Self::Pause | Self::Mute | Self::Ended => mpv_format_MPV_FORMAT_FLAG,
            Self::Width | Self::Height => mpv_format_MPV_FORMAT_INT64,
        }
    }

    // SAFETY: `data` must point to a value in the format of the property that
    // `id` was registered for.
    unsafe fn read(id: u64, data: *const c_void, playback: &mut Playback) {
        let Some(property) = Self::ALL
            .into_iter()
            .find(|property| *property as u64 == id)
        else {
            return;
        };
        // SAFETY: guaranteed by the caller.
        let (number, flag, side) = unsafe {
            match property {
                Self::Position | Self::Duration => (*data.cast::<f64>(), false, 0),
                Self::Pause | Self::Mute | Self::Ended => (0., *data.cast::<c_int>() != 0, 0),
                Self::Width | Self::Height => (0., false, *data.cast::<i64>()),
            }
        };
        let side = u32::try_from(side).unwrap_or(0);
        match property {
            Self::Position => playback.position = number,
            Self::Duration => playback.duration = number,
            Self::Pause => playback.is_paused = flag,
            Self::Mute => playback.is_muted = flag,
            Self::Ended => playback.has_ended = flag,
            Self::Width => playback.width = side,
            Self::Height => playback.height = side,
        }
    }
}

struct Renderer {
    context: ptr::NonNull<mpv_render_context>,
    mpv: Arc<Mpv>,
    _wake: Box<Sender<Wake>>,
}

// SAFETY: the render API may be used from any one thread at a time.
unsafe impl Send for Renderer {}

impl Renderer {
    fn new(mpv: Arc<Mpv>, wake: Sender<Wake>) -> Result<Self> {
        let wake = Box::new(wake);
        let mut context = ptr::null_mut();
        let mut parameters = [
            parameter(
                mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                MPV_RENDER_API_TYPE_SW.as_ptr(),
            ),
            END,
        ];
        // SAFETY: the parameter list is terminated, and the boxed sender lives
        // until `drop` frees the context.
        unsafe {
            check(mpv_render_context_create(
                &mut context,
                mpv.raw(),
                parameters.as_mut_ptr(),
            ))?;
            mpv_render_context_set_update_callback(
                context,
                Some(wake_for_frame),
                ptr::from_ref(&*wake).cast_mut().cast(),
            );
        }
        let context = ptr::NonNull::new(context)
            .ok_or_else(|| anyhow!("The media player could not start"))?;
        Ok(Self {
            context,
            mpv,
            _wake: wake,
        })
    }

    fn has_new_frame(&self) -> bool {
        // SAFETY: the context is live.
        let flags = unsafe { mpv_render_context_update(self.context.as_ptr()) };
        flags & u64::from(mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME) != 0
    }

    fn render(&self, width: u32, height: u32, format: &CStr) -> Option<RgbaImage> {
        let mut image = RgbaImage::new(width, height);
        if !image.as_ptr().cast::<u32>().is_aligned() {
            return None;
        }
        let size = [c_int::try_from(width).ok()?, c_int::try_from(height).ok()?];
        let stride = width as usize * BYTES_PER_PIXEL;
        let mut parameters = [
            parameter(mpv_render_param_type_MPV_RENDER_PARAM_SW_SIZE, &size),
            parameter(
                mpv_render_param_type_MPV_RENDER_PARAM_SW_FORMAT,
                format.as_ptr(),
            ),
            parameter(mpv_render_param_type_MPV_RENDER_PARAM_SW_STRIDE, &stride),
            parameter(
                mpv_render_param_type_MPV_RENDER_PARAM_SW_POINTER,
                image.as_mut_ptr(),
            ),
            END,
        ];
        // SAFETY: the buffer is aligned to whole pixels and holds `height` rows
        // of `stride` bytes, and every pointer outlives the call.
        let status =
            unsafe { mpv_render_context_render(self.context.as_ptr(), parameters.as_mut_ptr()) };
        check(status).ok()?;
        for pixel in image.pixels_mut() {
            pixel.0[3] = u8::MAX;
        }
        Some(image)
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY: the context is live, and is freed before the player it uses.
        unsafe { mpv_render_context_free(self.context.as_ptr()) }
    }
}

const END: mpv_render_param = mpv_render_param {
    type_: mpv_render_param_type_MPV_RENDER_PARAM_INVALID,
    data: ptr::null_mut(),
};

fn parameter<T>(kind: mpv_render_param_type, data: *const T) -> mpv_render_param {
    mpv_render_param {
        type_: kind,
        data: data.cast_mut().cast(),
    }
}

fn check(status: c_int) -> Result<()> {
    ensure!(status >= 0, "The media player failed ({status})");
    Ok(())
}

unsafe extern "C" fn wake_for_event(wake: *mut c_void) {
    // SAFETY: `wake` is the boxed sender registered in `Mpv::new`.
    let _ = unsafe { &*wake.cast::<Sender<Wake>>() }.send(Wake::Event);
}

unsafe extern "C" fn wake_for_frame(wake: *mut c_void) {
    // SAFETY: `wake` is the boxed sender registered in `Renderer::new`.
    let _ = unsafe { &*wake.cast::<Sender<Wake>>() }.send(Wake::Frame);
}

unsafe extern "C" fn open_stream(
    source: *mut c_void,
    _address: *mut c_char,
    info: *mut mpv_stream_cb_info,
) -> c_int {
    // SAFETY: `source` is the boxed source registered in `Mpv::new`, and mpv
    // provides a valid `info` to fill in.
    unsafe {
        let source = &*source.cast::<Source>();
        let Ok(reader) = source.store.open(source.media) else {
            return mpv_error_MPV_ERROR_LOADING_FAILED;
        };
        (*info).cookie = Box::into_raw(Box::new(reader)).cast();
        (*info).read_fn = Some(read_stream);
        (*info).seek_fn = Some(seek_stream);
        (*info).size_fn = Some(stream_size);
        (*info).close_fn = Some(close_stream);
    }
    0
}

unsafe extern "C" fn read_stream(reader: *mut c_void, buffer: *mut c_char, len: u64) -> i64 {
    // SAFETY: `reader` comes from `open_stream`, and mpv provides `len`
    // writable bytes, which are initialized before being borrowed.
    let (reader, buffer) = unsafe {
        buffer.write_bytes(0, len as usize);
        (
            &mut *reader.cast::<FileReader>(),
            slice::from_raw_parts_mut(buffer.cast::<u8>(), len as usize),
        )
    };
    reader.read(buffer).map_or(-1, |count| count as i64)
}

unsafe extern "C" fn seek_stream(reader: *mut c_void, offset: i64) -> i64 {
    // SAFETY: `reader` comes from `open_stream`.
    let reader = unsafe { &mut *reader.cast::<FileReader>() };
    u64::try_from(offset)
        .ok()
        .and_then(|offset| reader.seek(SeekFrom::Start(offset)).ok())
        .map_or(i64::from(mpv_error_MPV_ERROR_GENERIC), |offset| {
            offset as i64
        })
}

unsafe extern "C" fn stream_size(reader: *mut c_void) -> i64 {
    // SAFETY: `reader` comes from `open_stream`.
    unsafe { &*reader.cast::<FileReader>() }.len() as i64
}

unsafe extern "C" fn close_stream(reader: *mut c_void) {
    // SAFETY: `reader` comes from `open_stream`, and mpv closes it only once.
    drop(unsafe { Box::from_raw(reader.cast::<FileReader>()) });
}
