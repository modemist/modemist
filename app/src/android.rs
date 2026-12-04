//! Android: the Kotlin `UsbPlugin` lists modules and asks the user for USB
//! access; Rust takes over the device's file descriptor (nusb) and finds
//! the AT interface itself, as on the desktop.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use modemist_host::scan::{BoxFuture, Candidate, Opened, Scanner};
use modemist_host::usb;
use nusb::MaybeFuture;
use tauri::plugin::{PluginHandle, TauriPlugin};
use tauri::{Manager, Wry};

pub struct UsbHandle(pub PluginHandle<Wry>);

pub fn plugin() -> TauriPlugin<Wry> {
    tauri::plugin::Builder::new("usb")
        .setup(|app, api| {
            let h = api.register_android_plugin("app.modemist", "UsbPlugin")?;
            app.manage(UsbHandle(h));
            Ok(())
        })
        .build()
}

#[derive(serde::Deserialize)]
struct Listed {
    modules: Vec<Module>,
}

#[derive(serde::Deserialize)]
struct Module {
    name: String,
    vid: u16,
    pid: u16,
    product: String,
}

#[derive(serde::Deserialize)]
struct OpenedFd {
    fd: i32,
}

#[derive(serde::Deserialize)]
struct AudioList {
    devices: Vec<AudioDevice>,
    mic: bool,
}

#[derive(serde::Deserialize)]
struct AudioDevice {
    id: i32,
    name: String,
    input: bool,
    output: bool,
    vid: u16,
    pid: u16,
}

/// The USB sound devices as Kotlin lists them (AudioManager), for
/// `modemist_soundcard` (call sound on a module's USB sound card).
pub fn sound_lister(usb: PluginHandle<Wry>) -> modemist_soundcard::Lister {
    Box::new(move || {
        let l: AudioList = usb.run_mobile_plugin("listAudioDevices", ()).map_err(|e| e.to_string())?;
        if !l.mic {
            return Err("Modemist needs microphone access to carry call sound (allow it and call again)".into());
        }
        Ok(l.devices
            .into_iter()
            .map(|d| modemist_soundcard::Card {
                id: d.id.to_string(),
                name: d.name,
                model: String::new(),
                inputs: d.input as u32,
                outputs: d.output as u32,
                usb: d.vid != 0,
                vid: d.vid,
                pid: d.pid,
            })
            .collect())
    })
}

pub struct AndroidScanner {
    pub usb: PluginHandle<Wry>,
    pub profiles: Arc<modemist_profile::Registry>,
}

impl Scanner for AndroidScanner {
    fn scan(&self) -> BoxFuture<'_, io::Result<Vec<Candidate>>> {
        Box::pin(async move {
            let h = self.usb.clone();
            let l: Listed = tokio::task::spawn_blocking(move || h.run_mobile_plugin("listModules", ()))
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)?;
            Ok(l
                .modules
                .into_iter()
                .map(|m| {
                    let mut c = Candidate { key: m.name, vid: m.vid, pid: m.pid, name: m.product, ..Default::default() };
                    if let Some(name) = usb::download_mode(m.vid, m.pid) {
                        c.name = name.into();
                        c.no_at = true;
                        c.reason = "flashing mode: no AT port".into();
                    } else if let Some((p, mode)) = self.profiles.lookup_usb(m.vid, m.pid) {
                        c.name = p.name.clone();
                        if let Some(md) = mode {
                            c.mode = format!("{} ({})", md.name, md.value);
                            if md.no_at {
                                c.no_at = true;
                                c.reason = "this USB mode has no AT port".into();
                            }
                        }
                    }
                    c
                })
                .collect())
        })
    }

    fn open<'a>(&'a self, c: &'a Candidate) -> BoxFuture<'a, io::Result<Opened>> {
        Box::pin(async move {
            let h = self.usb.clone();
            let name = c.key.clone();
            let o: OpenedFd = tokio::task::spawn_blocking(move || h.run_mobile_plugin("openModule", serde_json::json!({"name": name})))
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)?;
            // Kotlin keeps its connection open; nusb gets its own copy.
            // SAFETY: dup of a valid descriptor Kotlin just opened.
            let dup = unsafe { libc::dup(o.fd) };
            if dup < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: dup returned a new descriptor that nobody else owns.
            let dev = nusb::Device::from_fd(unsafe { OwnedFd::from_raw_fd(dup) }).wait().map_err(io::Error::other)?;
            let documented = self
                .profiles
                .lookup_usb(c.vid, c.pid)
                .and_then(|(_, m)| m.and_then(|m| m.at_interface))
                .and_then(|n| u8::try_from(n).ok());
            let d = usb::described(c.key.clone(), c.vid, c.pid, c.name.clone(), usb::interfaces_of(&dev));
            let label = format!("android {}", c.key);
            let (s, _) = usb::find_at(&dev, &label, &d.at_candidates(documented), Duration::from_millis(800)).await?;
            let port = s.name.clone();
            Ok(Opened { stream: Box::new(s), port })
        })
    }
}
