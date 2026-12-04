//! macOS: listing devices (CoreAudio properties) and audio queues
//! (AudioToolbox), 8 kHz mono signed 16-bit in 20 ms buffers; the queues
//! convert from the device's own rate. The same calls as the Go version's
//! cgo code, declared by hand (a dozen functions; no binding crates).

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::Arc;

use modemist_media::FRAME_BYTES;

use crate::endpoint::{CardEndpoint, Shared};
use crate::{Card, Devices, usb_ids};

type OSStatus = i32;
type AudioObjectID = u32;
type CFStringRef = *const c_void;
type AudioQueueRef = *mut c_void;

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct StreamFormat {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut c_void,
    packet_description_count: u32,
}

type BufferRef = *mut AudioQueueBuffer;
type InputCallback = extern "C" fn(*mut c_void, AudioQueueRef, BufferRef, *const c_void, u32, *const c_void);
type OutputCallback = extern "C" fn(*mut c_void, AudioQueueRef, BufferRef);

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: AudioObjectID,
        addr: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> OSStatus;
    fn AudioObjectGetPropertyData(
        id: AudioObjectID,
        addr: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
    fn AudioObjectSetPropertyData(
        id: AudioObjectID,
        addr: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> CFStringRef;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewInput(
        format: *const StreamFormat,
        cb: InputCallback,
        user: *mut c_void,
        run_loop: *const c_void,
        run_loop_mode: CFStringRef,
        flags: u32,
        out: *mut AudioQueueRef,
    ) -> OSStatus;
    fn AudioQueueNewOutput(
        format: *const StreamFormat,
        cb: OutputCallback,
        user: *mut c_void,
        run_loop: *const c_void,
        run_loop_mode: CFStringRef,
        flags: u32,
        out: *mut AudioQueueRef,
    ) -> OSStatus;
    fn AudioQueueSetProperty(q: AudioQueueRef, id: u32, data: *const c_void, size: u32) -> OSStatus;
    fn AudioQueueAllocateBuffer(q: AudioQueueRef, size: u32, out: *mut BufferRef) -> OSStatus;
    fn AudioQueueEnqueueBuffer(q: AudioQueueRef, b: BufferRef, n: u32, descs: *const c_void) -> OSStatus;
    fn AudioQueueStart(q: AudioQueueRef, at: *const c_void) -> OSStatus;
    fn AudioQueueStop(q: AudioQueueRef, immediate: u8) -> OSStatus;
    fn AudioQueueDispose(q: AudioQueueRef, immediate: u8) -> OSStatus;
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const SYSTEM_OBJECT: AudioObjectID = 1;
const ELEMENT_MAIN: u32 = 0;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_INPUT: u32 = fourcc(b"inpt");
const SCOPE_OUTPUT: u32 = fourcc(b"outp");
const HARDWARE_DEVICES: u32 = fourcc(b"dev#");
const DEVICE_UID: u32 = fourcc(b"uid ");
const OBJECT_NAME: u32 = fourcc(b"lnam");
const MODEL_UID: u32 = fourcc(b"muid");
const STREAM_CONFIGURATION: u32 = fourcc(b"slay");
const TRANSPORT_TYPE: u32 = fourcc(b"tran");
const TRANSPORT_USB: u32 = fourcc(b"usb ");
const NOMINAL_SAMPLE_RATE: u32 = fourcc(b"nsrt");
const BUFFER_FRAME_SIZE: u32 = fourcc(b"fsiz");
const BUFFER_FRAME_SIZE_RANGE: u32 = fourcc(b"fsz#");
const QUEUE_CURRENT_DEVICE: u32 = fourcc(b"aqcd");
const FORMAT_LINEAR_PCM: u32 = fourcc(b"lpcm");
const FLAG_SIGNED_INTEGER: u32 = 1 << 2;
const FLAG_PACKED: u32 = 1 << 3;
const UTF8: u32 = 0x0800_0100;

fn address(selector: u32, scope: u32) -> PropertyAddress {
    PropertyAddress { selector, scope, element: ELEMENT_MAIN }
}

fn string_property(dev: AudioObjectID, selector: u32) -> String {
    let addr = address(selector, SCOPE_GLOBAL);
    let mut s: CFStringRef = null();
    let mut size = size_of::<CFStringRef>() as u32;
    // SAFETY: the property is a CFStringRef we own and release.
    let st = unsafe { AudioObjectGetPropertyData(dev, &addr, 0, null(), &mut size, (&raw mut s).cast()) };
    if st != 0 || s.is_null() {
        return String::new();
    }
    let mut buf = [0 as c_char; 512];
    // SAFETY: buf is writable for its length; s is a valid CFString.
    let ok = unsafe { CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8) };
    unsafe { CFRelease(s) };
    if ok == 0 {
        return String::new();
    }
    // SAFETY: CFStringGetCString wrote a NUL-terminated string.
    unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
}

fn u32_property(dev: AudioObjectID, selector: u32) -> u32 {
    let addr = address(selector, SCOPE_GLOBAL);
    let mut v = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: a UInt32 property into a u32.
    let st = unsafe { AudioObjectGetPropertyData(dev, &addr, 0, null(), &mut size, (&raw mut v).cast()) };
    if st == 0 { v } else { 0 }
}

/// Channels one way: the stream configuration is an AudioBufferList
/// (UInt32 count, then 16-byte AudioBuffers from offset 8, channels first).
fn channels(dev: AudioObjectID, input: bool) -> u32 {
    let addr = address(STREAM_CONFIGURATION, if input { SCOPE_INPUT } else { SCOPE_OUTPUT });
    let mut size = 0u32;
    // SAFETY: plain property size query.
    if unsafe { AudioObjectGetPropertyDataSize(dev, &addr, 0, null(), &mut size) } != 0 || size < 4 {
        return 0;
    }
    let mut raw = vec![0u64; (size as usize).div_ceil(8)]; // 8-aligned, like the struct
    // SAFETY: raw holds at least `size` bytes.
    if unsafe { AudioObjectGetPropertyData(dev, &addr, 0, null(), &mut size, raw.as_mut_ptr().cast()) } != 0 {
        return 0;
    }
    let bytes: Vec<u8> = raw.iter().flat_map(|w| w.to_ne_bytes()).take(size as usize).collect();
    let word = |off: usize| bytes.get(off..off + 4).map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
    let n = word(0).unwrap_or(0) as usize;
    (0..n).filter_map(|i| word(8 + i * 16)).sum()
}

fn f64_property(dev: AudioObjectID, selector: u32) -> Option<f64> {
    let addr = address(selector, SCOPE_GLOBAL);
    let mut v = 0f64;
    let mut size = size_of::<f64>() as u32;
    // SAFETY: a Float64 property into an f64.
    let st = unsafe { AudioObjectGetPropertyData(dev, &addr, 0, null(), &mut size, (&raw mut v).cast()) };
    (st == 0).then_some(v)
}

/// The device's IO buffer for this process: 20 ms, within what it allows.
///
/// CoreAudio moves sound in IO cycles of this size (default 512 frames: 64
/// ms on an 8 kHz card such as the QDC507's), and the audio queue asks for
/// as many of our 20 ms buffers as one cycle needs, all at once. A cycle
/// longer than the buffers in flight starves the queue every cycle (heard
/// as a click every 64 ms) and makes the page's voice wait in bursts. The
/// setting applies to this process only and lasts while it runs.
fn set_io_buffer(dev: AudioObjectID) -> Option<u32> {
    let rate = f64_property(dev, NOMINAL_SAMPLE_RATE).filter(|r| *r > 0.0)?;
    let addr = address(BUFFER_FRAME_SIZE_RANGE, SCOPE_GLOBAL);
    let mut range = [0f64; 2];
    let mut size = size_of::<[f64; 2]>() as u32;
    // SAFETY: an AudioValueRange (two Float64) into [f64; 2].
    let st = unsafe { AudioObjectGetPropertyData(dev, &addr, 0, null(), &mut size, range.as_mut_ptr().cast()) };
    let want = (rate * 0.020).round();
    let frames = if st == 0 && range[1] >= range[0] && range[1] > 0.0 { want.clamp(range[0], range[1]) } else { want } as u32;
    let addr = address(BUFFER_FRAME_SIZE, SCOPE_GLOBAL);
    // SAFETY: a UInt32 property from a u32.
    let st = unsafe { AudioObjectSetPropertyData(dev, &addr, 0, null(), size_of::<u32>() as u32, (&raw const frames).cast()) };
    (st == 0).then(|| u32_property(dev, BUFFER_FRAME_SIZE))
}

fn device_ids() -> Result<Vec<AudioObjectID>, String> {
    let addr = address(HARDWARE_DEVICES, SCOPE_GLOBAL);
    let mut size = 0u32;
    // SAFETY: plain property size query on the system object.
    let st = unsafe { AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &addr, 0, null(), &mut size) };
    if st != 0 {
        return Err(format!("CoreAudio: cannot list devices (OSStatus {st})"));
    }
    let mut ids = vec![0 as AudioObjectID; size as usize / size_of::<AudioObjectID>()];
    if ids.is_empty() {
        return Ok(ids);
    }
    // SAFETY: ids holds `size` bytes of AudioObjectIDs.
    let st = unsafe { AudioObjectGetPropertyData(SYSTEM_OBJECT, &addr, 0, null(), &mut size, ids.as_mut_ptr().cast()) };
    if st != 0 {
        return Err(format!("CoreAudio: cannot list devices (OSStatus {st})"));
    }
    ids.truncate(size as usize / size_of::<AudioObjectID>());
    Ok(ids)
}

pub(crate) fn cards() -> Result<Vec<Card>, String> {
    let ids = device_ids()?;
    if ids.is_empty() {
        return Ok(vec![]);
    }
    Ok(ids
        .into_iter()
        .map(|id| {
            let model = string_property(id, MODEL_UID);
            let usb = u32_property(id, TRANSPORT_TYPE) == TRANSPORT_USB;
            let (vid, pid) = if usb { usb_ids(&model).unwrap_or((0, 0)) } else { (0, 0) };
            Card {
                id: string_property(id, DEVICE_UID),
                name: string_property(id, OBJECT_NAME),
                model,
                inputs: channels(id, true),
                outputs: channels(id, false),
                usb,
                vid,
                pid,
            }
        })
        .collect())
}

fn format() -> StreamFormat {
    StreamFormat {
        sample_rate: 8000.0,
        format_id: FORMAT_LINEAR_PCM,
        format_flags: FLAG_SIGNED_INTEGER | FLAG_PACKED,
        bytes_per_packet: 2,
        frames_per_packet: 1,
        bytes_per_frame: 2,
        channels_per_frame: 1,
        bits_per_channel: 16,
        reserved: 0,
    }
}

extern "C" fn captured(user: *mut c_void, q: AudioQueueRef, b: BufferRef, _: *const c_void, _: u32, _: *const c_void) {
    // SAFETY: `user` is the Shared kept alive by Queues until both queues
    // are disposed; `b` is a buffer of this queue, 320 bytes allocated by
    // AudioQueueAllocateBuffer (aligned for i16).
    unsafe {
        let shared = &*(user as *const Shared);
        let buf = &*b;
        if !buf.data.is_null() && buf.size >= 2 {
            shared.captured(std::slice::from_raw_parts(buf.data as *const i16, buf.size as usize / 2));
        }
        AudioQueueEnqueueBuffer(q, b, 0, null());
    }
}

extern "C" fn wanted(user: *mut c_void, q: AudioQueueRef, b: BufferRef) {
    // SAFETY: as in `captured`.
    unsafe {
        let shared = &*(user as *const Shared);
        let buf = &mut *b;
        if !buf.data.is_null() {
            shared.fill(std::slice::from_raw_parts_mut(buf.data as *mut i16, buf.capacity as usize / 2));
            buf.size = buf.capacity;
        }
        AudioQueueEnqueueBuffer(q, b, 0, null());
    }
}

/// The two queues and the reference their callbacks hold.
struct Queues {
    input: AudioQueueRef,
    output: AudioQueueRef,
    ctx: *const Shared,
}

// SAFETY: audio queues may be stopped and disposed from any thread.
unsafe impl Send for Queues {}

impl Queues {
    /// Stops both queues (synchronously: no callback runs after) and drops
    /// the callbacks' reference.
    fn stop(self) {
        // SAFETY: the queues are ours; immediate stop + dispose wait for a
        // running callback to finish, so ctx is unused afterwards.
        unsafe {
            for q in [self.input, self.output] {
                if !q.is_null() {
                    AudioQueueStop(q, 1);
                    AudioQueueDispose(q, 1);
                }
            }
            drop(Arc::from_raw(self.ctx));
        }
    }
}

fn check(st: OSStatus, what: &str) -> Result<(), String> {
    if st == 0 { Ok(()) } else { Err(format!("CoreAudio: {what} failed (OSStatus {st})")) }
}

fn set_device(q: AudioQueueRef, uid: &str) -> Result<(), String> {
    let c = CString::new(uid).map_err(|_| format!("bad device id {uid:?}"))?;
    // SAFETY: c is NUL-terminated; the CFString is released after use.
    unsafe {
        let s = CFStringCreateWithCString(null(), c.as_ptr(), UTF8);
        if s.is_null() {
            return Err(format!("bad device id {uid:?}"));
        }
        let st = AudioQueueSetProperty(q, QUEUE_CURRENT_DEVICE, (&raw const s).cast(), size_of::<CFStringRef>() as u32);
        CFRelease(s);
        check(st, &format!("choosing {uid}"))
    }
}

/// Starts capture on `input` and playback on `output` (they may be the
/// same device).
fn start(q: &mut Queues, input: &str, output: &str) -> Result<(), String> {
    let f = format();
    let user = q.ctx as *mut c_void;
    // SAFETY: the format and callbacks outlive the queues; buffers are the
    // queues' own.
    unsafe {
        check(AudioQueueNewInput(&f, captured, user, null(), null(), 0, &mut q.input), "AudioQueueNewInput")?;
        set_device(q.input, input)?;
        check(AudioQueueNewOutput(&f, wanted, user, null(), null(), 0, &mut q.output), "AudioQueueNewOutput")?;
        set_device(q.output, output)?;
        for _ in 0..3 {
            let mut b: BufferRef = null_mut();
            check(AudioQueueAllocateBuffer(q.input, FRAME_BYTES as u32, &mut b), "AudioQueueAllocateBuffer")?;
            AudioQueueEnqueueBuffer(q.input, b, 0, null());
            let mut b: BufferRef = null_mut();
            check(AudioQueueAllocateBuffer(q.output, FRAME_BYTES as u32, &mut b), "AudioQueueAllocateBuffer")?;
            std::ptr::write_bytes((*b).data as *mut u8, 0, FRAME_BYTES);
            (*b).size = FRAME_BYTES as u32;
            AudioQueueEnqueueBuffer(q.output, b, 0, null());
        }
        check(AudioQueueStart(q.input, null()), "starting the capture")?;
        check(AudioQueueStart(q.output, null()), "starting the playback")?;
    }
    Ok(())
}

pub(crate) fn open(d: &Devices) -> Result<CardEndpoint, String> {
    // 20 ms IO cycles on both devices (see set_io_buffer); a device that
    // refuses keeps its own and the queue still works, in bursts
    let ids = device_ids()?;
    for dev in ids {
        let uid = string_property(dev, DEVICE_UID);
        if uid == d.input.id || uid == d.output.id {
            set_io_buffer(dev);
        }
    }
    let (shared, frames) = Shared::new();
    let mut q = Queues { input: null_mut(), output: null_mut(), ctx: Arc::into_raw(shared.clone()) };
    if let Err(e) = start(&mut q, &d.input.id, &d.output.id) {
        q.stop();
        let names = if d.input.id == d.output.id { d.input.name.clone() } else { format!("{} / {}", d.input.name, d.output.name) };
        return Err(format!("{names}: {e}"));
    }
    let name = if d.input.id == d.output.id { d.input.name.clone() } else { format!("{} + {}", d.input.name, d.output.name) };
    Ok(CardEndpoint::new(shared, frames, Box::new(move || q.stop()), name))
}
