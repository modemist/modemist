//! Android: AAudio.
//!
//! Native code gets no list of sound devices on Android: the app's Kotlin
//! side lists them (AudioManager, USB device / headset types) with the USB
//! ids it matched by product name, and hands that over through
//! [`set_lister`]. AAudio is API 26+ and the app runs from API 24, so it is
//! loaded at run time (libaaudio.so); without it opening fails and says so.
//!
//! Each direction is one stream on the chosen device id, shared mode, no
//! special performance mode (the framework path, which converts the rate),
//! 8 kHz mono 16-bit, 20 ms data callbacks into the shared queues
//! (endpoint.rs). Capturing needs the app's microphone permission.

use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, OnceLock};

use crate::endpoint::{CardEndpoint, Shared};
use crate::{Card, Devices};

/// Lists the sound devices (the app sets it, from Kotlin).
pub type Lister = Box<dyn Fn() -> Result<Vec<Card>, String> + Send + Sync>;

static LISTER: OnceLock<Lister> = OnceLock::new();

/// Gives the crate the app's way to list sound devices; the first one set
/// stays. [`crate::Card::id`] must be the AudioDeviceInfo id.
pub fn set_lister(f: Lister) {
    let _ = LISTER.set(f);
}

pub(crate) fn cards() -> Result<Vec<Card>, String> {
    match LISTER.get() {
        Some(f) => f(),
        None => Ok(vec![]),
    }
}

type Builder = c_void;
type Stream = c_void;
type DataCallback = extern "C" fn(*mut Stream, *mut c_void, *mut c_void, i32) -> i32;
type ErrorCallback = extern "C" fn(*mut Stream, *mut c_void, i32);

const DIRECTION_OUTPUT: i32 = 0;
const DIRECTION_INPUT: i32 = 1;
const FORMAT_PCM_I16: i32 = 1;
const SHARING_MODE_SHARED: i32 = 1;
const PERFORMANCE_MODE_NONE: i32 = 10;
const CALLBACK_CONTINUE: i32 = 0;
const RATE: i32 = 8000;

/// The AAudio functions this needs, from libaaudio.so.
struct Api {
    create_builder: unsafe extern "C" fn(*mut *mut Builder) -> i32,
    set_device_id: unsafe extern "C" fn(*mut Builder, i32),
    set_direction: unsafe extern "C" fn(*mut Builder, i32),
    set_sample_rate: unsafe extern "C" fn(*mut Builder, i32),
    set_channel_count: unsafe extern "C" fn(*mut Builder, i32),
    set_format: unsafe extern "C" fn(*mut Builder, i32),
    set_sharing_mode: unsafe extern "C" fn(*mut Builder, i32),
    set_performance_mode: unsafe extern "C" fn(*mut Builder, i32),
    set_frames_per_data_callback: unsafe extern "C" fn(*mut Builder, i32),
    set_data_callback: unsafe extern "C" fn(*mut Builder, DataCallback, *mut c_void),
    set_error_callback: unsafe extern "C" fn(*mut Builder, ErrorCallback, *mut c_void),
    open_stream: unsafe extern "C" fn(*mut Builder, *mut *mut Stream) -> i32,
    delete_builder: unsafe extern "C" fn(*mut Builder) -> i32,
    request_start: unsafe extern "C" fn(*mut Stream) -> i32,
    request_stop: unsafe extern "C" fn(*mut Stream) -> i32,
    close: unsafe extern "C" fn(*mut Stream) -> i32,
    get_sample_rate: unsafe extern "C" fn(*mut Stream) -> i32,
    result_text: unsafe extern "C" fn(i32) -> *const c_char,
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

// Each transmute's target is the `Api` field it is assigned to.
#[allow(clippy::missing_transmute_annotations)]
fn load() -> Result<Api, String> {
    // SAFETY: dlopen / dlsym of the system's AAudio library; each symbol is
    // cast to its documented signature (NDK aaudio/AAudio.h).
    unsafe {
        let h = libc::dlopen(c"libaaudio.so".as_ptr(), libc::RTLD_NOW);
        if h.is_null() {
            return Err("this Android has no AAudio (needs Android 8.0 or later)".into());
        }
        macro_rules! sym {
            ($name:literal) => {{
                let p = libc::dlsym(h, concat!($name, "\0").as_ptr() as *const c_char);
                if p.is_null() {
                    return Err(format!("AAudio lacks {}", $name));
                }
                std::mem::transmute::<*mut c_void, _>(p)
            }};
        }
        Ok(Api {
            create_builder: sym!("AAudio_createStreamBuilder"),
            set_device_id: sym!("AAudioStreamBuilder_setDeviceId"),
            set_direction: sym!("AAudioStreamBuilder_setDirection"),
            set_sample_rate: sym!("AAudioStreamBuilder_setSampleRate"),
            set_channel_count: sym!("AAudioStreamBuilder_setChannelCount"),
            set_format: sym!("AAudioStreamBuilder_setFormat"),
            set_sharing_mode: sym!("AAudioStreamBuilder_setSharingMode"),
            set_performance_mode: sym!("AAudioStreamBuilder_setPerformanceMode"),
            set_frames_per_data_callback: sym!("AAudioStreamBuilder_setFramesPerDataCallback"),
            set_data_callback: sym!("AAudioStreamBuilder_setDataCallback"),
            set_error_callback: sym!("AAudioStreamBuilder_setErrorCallback"),
            open_stream: sym!("AAudioStreamBuilder_openStream"),
            delete_builder: sym!("AAudioStreamBuilder_delete"),
            request_start: sym!("AAudioStream_requestStart"),
            request_stop: sym!("AAudioStream_requestStop"),
            close: sym!("AAudioStream_close"),
            get_sample_rate: sym!("AAudioStream_getSampleRate"),
            result_text: sym!("AAudio_convertResultToText"),
        })
    }
}

fn text(a: &Api, r: i32) -> String {
    // SAFETY: AAudio returns a static string for any result code.
    let p = unsafe { (a.result_text)(r) };
    if p.is_null() { format!("error {r}") } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

extern "C" fn heard(_: *mut Stream, user: *mut c_void, data: *mut c_void, frames: i32) -> i32 {
    // SAFETY: `user` is the Shared kept alive until both streams are closed;
    // `data` holds `frames` 16-bit mono samples (the format asked for).
    unsafe {
        let shared = &*(user as *const Shared);
        if !data.is_null() && frames > 0 {
            shared.captured(std::slice::from_raw_parts(data as *const i16, frames as usize));
        }
    }
    CALLBACK_CONTINUE
}

extern "C" fn wanted(_: *mut Stream, user: *mut c_void, data: *mut c_void, frames: i32) -> i32 {
    // SAFETY: as in `heard`; `data` is ours to fill with `frames` samples.
    unsafe {
        let shared = &*(user as *const Shared);
        if !data.is_null() && frames > 0 {
            shared.fill(std::slice::from_raw_parts_mut(data as *mut i16, frames as usize));
        }
    }
    CALLBACK_CONTINUE
}

/// The device went away (or the stream broke): reads end; the capability
/// closes the endpoint (a stream may not be closed from its callback).
extern "C" fn broke(_: *mut Stream, user: *mut c_void, _: i32) {
    // SAFETY: as in `heard`.
    unsafe { (*(user as *const Shared)).end_reads() };
}

/// The two streams and the reference their callbacks hold.
struct Streams {
    api: &'static Api,
    input: *mut Stream,
    output: *mut Stream,
    ctx: *const Shared,
}

// SAFETY: AAudio streams may be stopped and closed from any thread.
unsafe impl Send for Streams {}

impl Streams {
    fn stop(self) {
        // SAFETY: our own streams; close waits for a running callback, so
        // ctx is unused afterwards.
        unsafe {
            for s in [self.input, self.output] {
                if !s.is_null() {
                    (self.api.request_stop)(s);
                    (self.api.close)(s);
                }
            }
            drop(Arc::from_raw(self.ctx));
        }
    }
}

fn open_stream(a: &'static Api, device: i32, direction: i32, user: *mut c_void) -> Result<*mut Stream, String> {
    // SAFETY: builder calls in the documented order; the builder is always
    // deleted; the callbacks are plain functions.
    unsafe {
        let mut b: *mut Builder = std::ptr::null_mut();
        let r = (a.create_builder)(&mut b);
        if r != 0 {
            return Err(format!("AAudio: {}", text(a, r)));
        }
        (a.set_device_id)(b, device);
        (a.set_direction)(b, direction);
        (a.set_sample_rate)(b, RATE);
        (a.set_channel_count)(b, 1);
        (a.set_format)(b, FORMAT_PCM_I16);
        (a.set_sharing_mode)(b, SHARING_MODE_SHARED);
        (a.set_performance_mode)(b, PERFORMANCE_MODE_NONE);
        (a.set_frames_per_data_callback)(b, 160);
        (a.set_data_callback)(b, if direction == DIRECTION_INPUT { heard } else { wanted }, user);
        (a.set_error_callback)(b, broke, user);
        let mut s: *mut Stream = std::ptr::null_mut();
        let r = (a.open_stream)(b, &mut s);
        (a.delete_builder)(b);
        if r != 0 || s.is_null() {
            return Err(format!("AAudio: opening device {device}: {}", text(a, r)));
        }
        let rate = (a.get_sample_rate)(s);
        if rate != RATE {
            (a.close)(s);
            return Err(format!("AAudio: device {device} runs at {rate} Hz, not 8000"));
        }
        Ok(s)
    }
}

fn device_id(c: &Card) -> Result<i32, String> {
    c.id.parse().map_err(|_| format!("{}: not an Android sound device id", c.id))
}

fn start(q: &mut Streams, input: i32, output: i32) -> Result<(), String> {
    let user = q.ctx as *mut c_void;
    q.input = open_stream(q.api, input, DIRECTION_INPUT, user)?;
    q.output = open_stream(q.api, output, DIRECTION_OUTPUT, user)?;
    for s in [q.input, q.output] {
        // SAFETY: an open stream of ours.
        let r = unsafe { (q.api.request_start)(s) };
        if r != 0 {
            return Err(format!("AAudio: starting: {}", text(q.api, r)));
        }
    }
    Ok(())
}

pub(crate) fn open(d: &Devices) -> Result<CardEndpoint, String> {
    let a = api()?;
    let (input, output) = (device_id(&d.input)?, device_id(&d.output)?);
    let (shared, frames) = Shared::new();
    let mut q = Streams { api: a, input: std::ptr::null_mut(), output: std::ptr::null_mut(), ctx: Arc::into_raw(shared.clone()) };
    let names = if d.input.id == d.output.id { d.input.name.clone() } else { format!("{} + {}", d.input.name, d.output.name) };
    if let Err(e) = start(&mut q, input, output) {
        q.stop();
        return Err(format!("{names}: {e}"));
    }
    Ok(CardEndpoint::new(shared, frames, Box::new(move || q.stop()), names))
}
