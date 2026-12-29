//! Sound output through PulseAudio, for Sailfish OS, where ALSA can't reach it (there's no ALSA plugin for
//! PulseAudio) and cpal has no PulseAudio support.
//!
//! libpulse is loaded when the stream opens, so building needs nothing of it. The app also tells
//! Sailfish's audio policy that it's a game, through libaudioresource, as apps there must for their
//! sound to be routed and for calls to pause it. Sailfish then sends it to the phone's media output,
//! which adds a fixed delay (80 ms on an Xperia X); the buffer here is kept small to add little more.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

type Pointer = *mut c_void;

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const SAMPLE_FLOAT32LE: c_int = 5;
const CONTEXT_READY: c_int = 4;
const STREAM_READY: c_int = 2;
const SEEK_RELATIVE: c_int = 0;
const STREAM_NOFLAGS: c_int = 0;
// Game, in libaudioresource's audioresource_type_t
const AUDIO_RESOURCE_GAME: c_int = 1;

type WriteCallback = unsafe extern "C" fn(Pointer, usize, Pointer);

/// The libpulse functions used, looked up once
struct Pulse {
    _library: libloading::Library,
    mainloop_new: unsafe extern "C" fn() -> Pointer,
    mainloop_start: unsafe extern "C" fn(Pointer) -> c_int,
    mainloop_stop: unsafe extern "C" fn(Pointer),
    mainloop_free: unsafe extern "C" fn(Pointer),
    mainloop_lock: unsafe extern "C" fn(Pointer),
    mainloop_unlock: unsafe extern "C" fn(Pointer),
    mainloop_get_api: unsafe extern "C" fn(Pointer) -> Pointer,
    context_new: unsafe extern "C" fn(Pointer, *const c_char) -> Pointer,
    context_connect: unsafe extern "C" fn(Pointer, *const c_char, c_int, Pointer) -> c_int,
    context_get_state: unsafe extern "C" fn(Pointer) -> c_int,
    context_disconnect: unsafe extern "C" fn(Pointer),
    context_unref: unsafe extern "C" fn(Pointer),
    stream_new: unsafe extern "C" fn(Pointer, *const c_char, *const SampleSpec, Pointer) -> Pointer,
    stream_set_write_callback: unsafe extern "C" fn(Pointer, Option<WriteCallback>, Pointer),
    stream_connect_playback:
        unsafe extern "C" fn(Pointer, *const c_char, *const BufferAttr, c_int, Pointer, Pointer) -> c_int,
    stream_get_state: unsafe extern "C" fn(Pointer) -> c_int,
    stream_begin_write: unsafe extern "C" fn(Pointer, *mut Pointer, *mut usize) -> c_int,
    stream_write: unsafe extern "C" fn(Pointer, *const c_void, usize, Pointer, i64, c_int) -> c_int,
    stream_cork: unsafe extern "C" fn(Pointer, c_int, Pointer, Pointer) -> Pointer,
    stream_disconnect: unsafe extern "C" fn(Pointer) -> c_int,
    stream_unref: unsafe extern "C" fn(Pointer),
    operation_unref: unsafe extern "C" fn(Pointer),
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
    context_errno: unsafe extern "C" fn(Pointer) -> c_int,
}

impl Pulse {
    fn load() -> Result<Self, String> {
        // SAFETY: libpulse's initialisers have no requirements, and each symbol has the type it's given
        unsafe {
            let library = libloading::Library::new("libpulse.so.0").map_err(|e| format!("No libpulse: {e}"))?;
            macro_rules! get {
                ($name:literal) => {
                    *library.get(concat!($name, "\0").as_bytes()).map_err(|e| format!("{}: {e}", $name))?
                };
            }
            Ok(Self {
                mainloop_new: get!("pa_threaded_mainloop_new"),
                mainloop_start: get!("pa_threaded_mainloop_start"),
                mainloop_stop: get!("pa_threaded_mainloop_stop"),
                mainloop_free: get!("pa_threaded_mainloop_free"),
                mainloop_lock: get!("pa_threaded_mainloop_lock"),
                mainloop_unlock: get!("pa_threaded_mainloop_unlock"),
                mainloop_get_api: get!("pa_threaded_mainloop_get_api"),
                context_new: get!("pa_context_new"),
                context_connect: get!("pa_context_connect"),
                context_get_state: get!("pa_context_get_state"),
                context_disconnect: get!("pa_context_disconnect"),
                context_unref: get!("pa_context_unref"),
                stream_new: get!("pa_stream_new"),
                stream_set_write_callback: get!("pa_stream_set_write_callback"),
                stream_connect_playback: get!("pa_stream_connect_playback"),
                stream_get_state: get!("pa_stream_get_state"),
                stream_begin_write: get!("pa_stream_begin_write"),
                stream_write: get!("pa_stream_write"),
                stream_cork: get!("pa_stream_cork"),
                stream_disconnect: get!("pa_stream_disconnect"),
                stream_unref: get!("pa_stream_unref"),
                operation_unref: get!("pa_operation_unref"),
                strerror: get!("pa_strerror"),
                context_errno: get!("pa_context_errno"),
                _library: library,
            })
        }
    }

    fn error(&self, context: Pointer) -> String {
        // SAFETY: the context is live, and pa_strerror returns a static string
        unsafe { CStr::from_ptr((self.strerror)((self.context_errno)(context))).to_string_lossy().into_owned() }
    }
}

/// What the write callback needs
struct Writer {
    pulse: *const Pulse,
    render: Box<dyn FnMut(&mut [f32]) + Send>,
}

/// PulseAudio asks for `bytes` more sound, on its mainloop thread
unsafe extern "C" fn write(stream: Pointer, bytes: usize, userdata: Pointer) {
    // SAFETY: userdata is the Writer, which outlives the stream; PulseAudio calls this on one thread
    let writer = unsafe { &mut *(userdata as *mut Writer) };
    let pulse = unsafe { &*writer.pulse };
    let mut left = bytes;
    while left > 0 {
        let mut data: Pointer = null_mut();
        let mut size = left;
        // SAFETY: PulseAudio gives a buffer of `size` bytes, which we fill and hand back
        unsafe {
            if (pulse.stream_begin_write)(stream, &mut data, &mut size) < 0 || data.is_null() || size == 0 {
                return;
            }
            let samples = std::slice::from_raw_parts_mut(data as *mut f32, size / 4);
            (writer.render)(samples);
            if (pulse.stream_write)(stream, data, samples.len() * 4, null_mut(), 0, SEEK_RELATIVE) < 0 {
                return;
            }
        }
        left = left.saturating_sub(size);
    }
}

pub struct PulseOutput {
    pulse: Box<Pulse>,
    mainloop: Pointer,
    context: Pointer,
    stream: Pointer,
    /// Used by the write callback until the stream is disconnected
    writer: Box<Writer>,
}

// SAFETY: the PulseAudio objects are only used with the mainloop locked
unsafe impl Send for PulseOutput {}

impl PulseOutput {
    /// Play what `render` makes, interleaved, `buffer_frames` at a time
    pub fn open(
        sample_rate: u32,
        channels: u8,
        buffer_frames: u32,
        render: impl FnMut(&mut [f32]) + Send + 'static,
    ) -> Result<Self, String> {
        acquire_audio_resource();
        let pulse = Box::new(Pulse::load()?);
        // Both are boxed, so the pointers to them stay valid as `output` moves
        let writer = Box::new(Writer { pulse: &*pulse, render: Box::new(render) });
        // SAFETY: libpulse's documented sequence, with the mainloop locked while it's running
        unsafe {
            let mainloop = (pulse.mainloop_new)();
            if mainloop.is_null() {
                return Err("Can't make a PulseAudio mainloop".into());
            }
            let context = (pulse.context_new)((pulse.mainloop_get_api)(mainloop), c"Lightningbeam".as_ptr());
            let mut output = Self { pulse, mainloop, context, stream: null_mut(), writer };
            // Boxed, so it stays put while `output` changes
            let pulse = &*(&*output.pulse as *const Pulse);
            if context.is_null() || (pulse.context_connect)(context, std::ptr::null(), 0, null_mut()) < 0 {
                return Err(format!("Can't reach PulseAudio: {}", pulse.error(context)));
            }
            if (pulse.mainloop_start)(mainloop) < 0 {
                return Err("Can't start the PulseAudio mainloop".into());
            }
            output.wait_until("connecting to PulseAudio", |p| {
                let state = (p.pulse.context_get_state)(p.context);
                (state == CONTEXT_READY).then_some(()).ok_or(state > CONTEXT_READY)
            })?;

            (pulse.mainloop_lock)(mainloop);
            let spec = SampleSpec { format: SAMPLE_FLOAT32LE, rate: sample_rate, channels };
            let stream = (pulse.stream_new)(context, c"Lightningbeam".as_ptr(), &spec, null_mut());
            if stream.is_null() {
                (pulse.mainloop_unlock)(mainloop);
                return Err(format!("Can't make a PulseAudio stream: {}", pulse.error(context)));
            }
            output.stream = stream;
            let writer: *mut Writer = &mut *output.writer;
            (pulse.stream_set_write_callback)(stream, Some(write), writer as Pointer);
            // Without PA_STREAM_ADJUST_LATENCY, tlength is how much PulseAudio keeps buffered: two of
            // our buffers, so one can be made while the other plays
            let bytes = buffer_frames * channels as u32 * 4;
            let attr = BufferAttr { maxlength: u32::MAX, tlength: bytes * 2, prebuf: u32::MAX, minreq: bytes, fragsize: u32::MAX };
            let connected = (pulse.stream_connect_playback)(stream, std::ptr::null(), &attr, STREAM_NOFLAGS, null_mut(), null_mut());
            (pulse.mainloop_unlock)(mainloop);
            if connected < 0 {
                return Err(format!("Can't play through PulseAudio: {}", pulse.error(context)));
            }
            output.wait_until("opening the PulseAudio stream", |p| {
                let state = (p.pulse.stream_get_state)(p.stream);
                (state == STREAM_READY).then_some(()).ok_or(state > STREAM_READY)
            })?;
            Ok(output)
        }
    }

    /// Checks `ready` with the mainloop locked until it's Ok, or it fails (Err(true)) or takes too long
    fn wait_until(&self, what: &str, ready: impl Fn(&Self) -> Result<(), bool>) -> Result<(), String> {
        let start = Instant::now();
        loop {
            // SAFETY: the mainloop is running
            let state = unsafe {
                (self.pulse.mainloop_lock)(self.mainloop);
                let state = ready(self);
                (self.pulse.mainloop_unlock)(self.mainloop);
                state
            };
            match state {
                Ok(()) => return Ok(()),
                Err(true) => return Err(format!("Failed {what}: {}", self.pulse.error(self.context))),
                Err(false) if start.elapsed() > Duration::from_secs(5) => return Err(format!("Timed out {what}")),
                Err(false) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// Stop or start asking for sound
    pub fn cork(&self, cork: bool) {
        // SAFETY: the stream is live, and the mainloop is locked while it's used
        unsafe {
            (self.pulse.mainloop_lock)(self.mainloop);
            let operation = (self.pulse.stream_cork)(self.stream, cork as c_int, null_mut(), null_mut());
            if !operation.is_null() {
                (self.pulse.operation_unref)(operation);
            }
            (self.pulse.mainloop_unlock)(self.mainloop);
        }
    }
}

impl Drop for PulseOutput {
    fn drop(&mut self) {
        // SAFETY: the stream and context are disconnected with the mainloop locked, then it's stopped
        // before anything is freed, so the write callback can't run any more
        unsafe {
            let pulse = &self.pulse;
            (pulse.mainloop_lock)(self.mainloop);
            if !self.stream.is_null() {
                (pulse.stream_set_write_callback)(self.stream, None, null_mut());
                (pulse.stream_disconnect)(self.stream);
                (pulse.stream_unref)(self.stream);
            }
            if !self.context.is_null() {
                (pulse.context_disconnect)(self.context);
                (pulse.context_unref)(self.context);
            }
            (pulse.mainloop_unlock)(self.mainloop);
            (pulse.mainloop_stop)(self.mainloop);
            (pulse.mainloop_free)(self.mainloop);
        }
    }
}

/// Tell Sailfish's audio policy the app plays sound as a game does, once. libaudioresource answers
/// through GLib, so it gets a GLib mainloop of its own.
fn acquire_audio_resource() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::Builder::new()
            .name("audioresource".into())
            .spawn(|| {
                // SAFETY: each symbol has the type it's given; the resource and loop live as long as the app
                unsafe {
                    type Granted = unsafe extern "C" fn(Pointer, bool, Pointer);
                    unsafe extern "C" fn granted(_: Pointer, acquired: bool, _: Pointer) {
                        eprintln!("[AUDIO] Sailfish audio resource {}", if acquired { "granted" } else { "lost" });
                    }
                    let (Ok(resource), Ok(glib)) = (
                        libloading::Library::new("libaudioresource.so.1"),
                        libloading::Library::new("libglib-2.0.so.0"),
                    ) else {
                        return eprintln!("[AUDIO] No libaudioresource, so Sailfish may not route the sound");
                    };
                    let (Ok(init), Ok(acquire), Ok(loop_new), Ok(loop_run)) = (
                        resource.get::<unsafe extern "C" fn(c_int, Granted, Pointer) -> Pointer>(b"audioresource_init\0"),
                        resource.get::<unsafe extern "C" fn(Pointer)>(b"audioresource_acquire\0"),
                        glib.get::<unsafe extern "C" fn(Pointer, c_int) -> Pointer>(b"g_main_loop_new\0"),
                        glib.get::<unsafe extern "C" fn(Pointer)>(b"g_main_loop_run\0"),
                    ) else {
                        return eprintln!("[AUDIO] libaudioresource is missing functions");
                    };
                    let handle = init(AUDIO_RESOURCE_GAME, granted, null_mut());
                    if handle.is_null() {
                        return eprintln!("[AUDIO] Couldn't set up the Sailfish audio resource");
                    }
                    acquire(handle);
                    loop_run(loop_new(null_mut(), 0));
                }
            })
            .ok();
        // Its policy group applies to streams opened once it's granted
        std::thread::sleep(Duration::from_millis(300));
    });
}
