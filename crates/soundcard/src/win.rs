//! Windows: WASAPI.
//!
//! Endpoints come from the MMDevice API. An endpoint's USB ids come from its
//! device topology: the endpoint's connector is connected to the USB audio
//! driver's filter, whose id carries `usb#vid_XXXX&pid_XXXX`. Each direction
//! runs in shared mode with the audio engine converting to and from 8 kHz
//! mono 16-bit (AUTOCONVERTPCM), event-driven, on a thread of its own with
//! its own COM apartment; the queues and the cushion are the shared ones
//! (endpoint.rs).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IDeviceTopology, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, eAll, eCapture,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, Interface, PWSTR};

use crate::endpoint::{CardEndpoint, Shared};
use crate::{Card, Devices, usb_ids_in_path};

/// The engine's buffer each way (40 ms).
const BUFFER_100NS: i64 = 400_000;

/// COM for the current thread while this lives (multithreaded; a thread
/// that already has a single-threaded apartment keeps it).
struct Com(bool);

impl Com {
    fn init() -> Com {
        // SAFETY: plain COM initialisation for this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Com(hr.is_ok() && hr != RPC_E_CHANGED_MODE)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

fn e(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |x| format!("WASAPI: {what}: {x}")
}

/// A COM-allocated string, freed after reading.
fn take(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: p is a NUL-terminated string COM allocated for us.
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.as_ptr() as *const _)) };
    s
}

fn friendly_name(d: &IMMDevice) -> String {
    // SAFETY: read-only property store of a live device.
    unsafe {
        let Ok(store) = d.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(v) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        PropVariantToStringAlloc(&v).map(take).unwrap_or_default()
    }
}

/// What the endpoint's connector is connected to (the driver's filter).
fn connected_to(d: &IMMDevice) -> String {
    // SAFETY: COM calls on a live device; the string is freed by `take`.
    unsafe {
        let Ok(t) = d.Activate::<IDeviceTopology>(CLSCTX_ALL, None) else { return String::new() };
        let Ok(c) = t.GetConnector(0) else { return String::new() };
        c.GetDeviceIdConnectedTo().map(take).unwrap_or_default()
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    // SAFETY: creating the system's device enumerator.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(e("device enumerator"))
}

pub(crate) fn cards() -> Result<Vec<Card>, String> {
    let _com = Com::init();
    let en = enumerator()?;
    // SAFETY: COM calls on objects we hold.
    let list = unsafe { en.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE) }.map_err(e("listing endpoints"))?;
    let n = unsafe { list.GetCount() }.map_err(e("listing endpoints"))?;
    let mut out = Vec::new();
    for i in 0..n {
        let Ok(d) = (unsafe { list.Item(i) }) else { continue };
        let Ok(id) = (unsafe { d.GetId() }).map(take) else { continue };
        let capture = d.cast::<IMMEndpoint>().ok().and_then(|ep| unsafe { ep.GetDataFlow() }.ok()) == Some(eCapture);
        let filter = connected_to(&d);
        let ids = usb_ids_in_path(&filter);
        out.push(Card {
            id,
            name: friendly_name(&d),
            model: filter,
            inputs: capture as u32,
            outputs: (!capture) as u32,
            usb: ids.is_some(),
            vid: ids.map_or(0, |x| x.0),
            pid: ids.map_or(0, |x| x.1),
        });
    }
    Ok(out)
}

fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: 8000,
        nAvgBytesPerSec: 16000,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// An event handle closed on drop.
struct Event(HANDLE);

impl Event {
    fn new() -> Result<Event, String> {
        // SAFETY: an unnamed auto-reset event.
        unsafe { CreateEventW(None, false, false, None) }.map(Event).map_err(e("event"))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: our own handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Opens the endpoint `id` and initialises a shared-mode, event-driven
/// client at 8 kHz mono 16-bit.
fn client(id: &str, ev: &Event) -> Result<IAudioClient, String> {
    let en = enumerator()?;
    let f = format();
    // SAFETY: COM calls; the format outlives Initialize.
    unsafe {
        let d = en.GetDevice(&HSTRING::from(id)).map_err(e("finding the endpoint"))?;
        let c: IAudioClient = d.Activate(CLSCTX_ALL, None).map_err(e("opening the endpoint"))?;
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        c.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_100NS, 0, &f, None).map_err(e("8 kHz mono 16-bit"))?;
        c.SetEventHandle(ev.0).map_err(e("event"))?;
        Ok(c)
    }
}

/// The capture side: what the card hears goes to `shared` until `stop`.
fn capture(id: String, shared: Arc<Shared>, stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<(), String>>) {
    let _com = Com::init();
    let setup = || -> Result<(Event, IAudioClient, IAudioCaptureClient), String> {
        let ev = Event::new()?;
        let c = client(&id, &ev)?;
        // SAFETY: COM calls on the initialised client.
        let cap: IAudioCaptureClient = unsafe { c.GetService() }.map_err(e("capture service"))?;
        unsafe { c.Start() }.map_err(e("starting the capture"))?;
        Ok((ev, c, cap))
    };
    let (ev, c, cap) = match setup() {
        Ok(x) => {
            let _ = ready.send(Ok(()));
            x
        }
        Err(why) => {
            let _ = ready.send(Err(why));
            return;
        }
    };
    let mut zeros = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: waits on our own event; at most 100 ms, then the stop flag.
        unsafe { WaitForSingleObject(ev.0, 100) };
        loop {
            // SAFETY: COM calls on the started client; the buffer is read
            // before it is released.
            match unsafe { cap.GetNextPacketSize() } {
                Ok(n) if n > 0 => {}
                Ok(_) => break,
                Err(_) => {
                    shared.end_reads(); // the card went away
                    return;
                }
            }
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
            if unsafe { cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }.is_err() {
                break;
            }
            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                zeros.resize(frames as usize, 0i16);
                shared.captured(&zeros);
            } else {
                // SAFETY: `frames` 16-bit mono samples at `data` (our format).
                shared.captured(unsafe { std::slice::from_raw_parts(data as *const i16, frames as usize) });
            }
            let _ = unsafe { cap.ReleaseBuffer(frames) };
        }
    }
    let _ = unsafe { c.Stop() };
}

/// The playback side: keeps the engine's buffer filled from `shared`
/// (silence where nothing is queued) until `stop`.
fn render(id: String, shared: Arc<Shared>, stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<(), String>>) {
    let _com = Com::init();
    let setup = || -> Result<(Event, IAudioClient, IAudioRenderClient, u32), String> {
        let ev = Event::new()?;
        let c = client(&id, &ev)?;
        // SAFETY: COM calls on the initialised client.
        let size = unsafe { c.GetBufferSize() }.map_err(e("buffer size"))?;
        let r: IAudioRenderClient = unsafe { c.GetService() }.map_err(e("render service"))?;
        // start with a buffer of silence
        unsafe {
            let p = r.GetBuffer(size).map_err(e("first buffer"))?;
            std::ptr::write_bytes(p, 0, size as usize * 2);
            r.ReleaseBuffer(size, 0).map_err(e("first buffer"))?;
            c.Start().map_err(e("starting the playback"))?;
        }
        Ok((ev, c, r, size))
    };
    let (ev, c, r, size) = match setup() {
        Ok(x) => {
            let _ = ready.send(Ok(()));
            x
        }
        Err(why) => {
            let _ = ready.send(Err(why));
            return;
        }
    };
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: as in `capture`; the buffer is written before release.
        unsafe { WaitForSingleObject(ev.0, 100) };
        let Ok(pad) = (unsafe { c.GetCurrentPadding() }) else { break };
        let n = size.saturating_sub(pad);
        if n == 0 {
            continue;
        }
        let Ok(p) = (unsafe { r.GetBuffer(n) }) else { continue };
        shared.fill(unsafe { std::slice::from_raw_parts_mut(p as *mut i16, n as usize) });
        let _ = unsafe { r.ReleaseBuffer(n, 0) };
    }
    let _ = unsafe { c.Stop() };
}

pub(crate) fn open(d: &Devices) -> Result<CardEndpoint, String> {
    let (shared, frames) = Shared::new();
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let mut threads: Vec<JoinHandle<()>> = Vec::new();
    for (input, id) in [(true, d.input.id.clone()), (false, d.output.id.clone())] {
        let (s, st, t) = (shared.clone(), stop.clone(), tx.clone());
        let name = if input { "modemist-card-in" } else { "modemist-card-out" };
        let h = std::thread::Builder::new().name(name.into()).spawn(move || {
            if input { capture(id, s, st, t) } else { render(id, s, st, t) }
        });
        match h {
            Ok(h) => threads.push(h),
            Err(x) => {
                let _ = tx.send(Err(format!("starting a sound thread: {x}")));
            }
        }
    }
    drop(tx);
    let mut why = None;
    for _ in 0..2 {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => {}
            Ok(Err(x)) => why = why.or(Some(x)),
            Err(_) => why = why.or(Some("WASAPI: the card did not start".into())),
        }
    }
    let halt = {
        let stop = stop.clone();
        move || {
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
        }
    };
    if let Some(x) = why {
        halt();
        let names = if d.input.id == d.output.id { d.input.name.clone() } else { format!("{} / {}", d.input.name, d.output.name) };
        return Err(format!("{names}: {x}"));
    }
    let name = if d.input.id == d.output.id { d.input.name.clone() } else { format!("{} + {}", d.input.name, d.output.name) };
    Ok(CardEndpoint::new(shared, frames, Box::new(halt), name))
}
