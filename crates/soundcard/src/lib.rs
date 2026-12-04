//! The module's USB sound card on this computer, as a call-sound source (a
//! port of the Go `media/hostcard*.go`).
//!
//! Modules whose call audio template hands the sound to a USB sound card
//! (`uac_at`, e.g. the RM500Q after `AT+QPCMV=1,2`) show up on the computer
//! as an ordinary sound card. [`HostCard`] finds it by the module's USB ids
//! and carries 8 kHz mono 16-bit frames between it and the call's WebRTC
//! connection ([`modemist_media::Source`]).
//!
//! A module's card may be one device with input and output, or two devices
//! with the same USB ids, one each way: macOS shows the DJI QDC507's as
//! "AC Interface" (input only) and "AS Interface" (output only).
//!
//! Platforms, each converting from the card's own rate to 8 kHz:
//! - macOS: CoreAudio audio queues;
//! - Windows: WASAPI, shared mode (the engine converts);
//! - Android: AAudio (API 26+). Android gives native code no list of sound
//!   devices: the app lists them in Kotlin (AudioManager) and hands the
//!   list over with [`set_lister`];
//! - elsewhere [`cards`] lists nothing and opening fails.

#[cfg(target_os = "android")]
mod android;
mod endpoint;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

use std::io;
use std::sync::Arc;

use modemist_media::{BoxFuture, Endpoint, Error, Source};
use serde::Serialize;

#[cfg(target_os = "android")]
pub use android::{Lister, set_lister};
pub use endpoint::CardEndpoint;

/// Whether this build can open sound cards.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", windows, target_os = "android"));

/// A sound card (device) on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Card {
    /// The system's id for it (CoreAudio device UID).
    pub id: String,
    pub name: String,
    /// CoreAudio model UID; for USB `<product>:<VID>:<PID>` (hex).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    pub inputs: u32,
    pub outputs: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub usb: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub vid: u16,
    #[serde(skip_serializing_if = "is_zero")]
    pub pid: u16,
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

/// This computer's sound cards.
pub fn cards() -> Result<Vec<Card>, String> {
    #[cfg(target_os = "macos")]
    return mac::cards();
    #[cfg(windows)]
    return win::cards();
    #[cfg(target_os = "android")]
    return android::cards();
    #[cfg(not(any(target_os = "macos", windows, target_os = "android")))]
    Ok(vec![])
}

/// `…usb#vid_2c7c&pid_0125…` (any case) in a Windows device path → the ids.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn usb_ids_in_path(path: &str) -> Option<(u16, u16)> {
    let l = path.to_ascii_lowercase();
    let i = l.find("usb#vid_").or_else(|| l.find("usb\\vid_"))? + 4;
    let rest = &l[i..];
    let vid = u16::from_str_radix(rest.get(4..8)?, 16).ok()?;
    let p = rest.find("pid_")?;
    let pid = u16::from_str_radix(rest.get(p + 4..p + 8)?, 16).ok()?;
    Some((vid, pid))
}

/// `…:VVVV:PPPP` (hex) at the end of a CoreAudio model UID.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn usb_ids(model: &str) -> Option<(u16, u16)> {
    let mut parts = model.rsplit(':');
    let pid = u16::from_str_radix(parts.next()?, 16).ok()?;
    let vid = u16::from_str_radix(parts.next()?, 16).ok()?;
    parts.next()?; // a product before them
    Some((vid, pid))
}

/// The module's sound card on this computer: found by the module's USB ids,
/// or by a device id the user picked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostCard {
    pub vid: u16,
    pub pid: u16,
    /// A device picked by id (with input and output); overrides the ids.
    pub id: Option<String>,
}

/// Which devices carry the two directions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Devices {
    /// The far end's voice comes from here.
    pub input: Card,
    /// Ours goes here.
    pub output: Card,
}

impl HostCard {
    /// The module's card by its USB ids.
    pub fn usb(vid: u16, pid: u16) -> HostCard {
        HostCard { vid, pid, id: None }
    }

    /// A device by its id.
    pub fn by_id(id: impl Into<String>) -> HostCard {
        HostCard { id: Some(id.into()), ..HostCard::default() }
    }

    /// Picks the devices among `cards`: one with both directions if there
    /// is one, otherwise an input and an output with the same USB ids.
    pub fn pick(&self, cards: &[Card]) -> Result<Devices, String> {
        let missing = || format!("{} is not among this computer's sound cards", self.name());
        if let Some(id) = &self.id {
            let c = cards.iter().find(|c| &c.id == id).ok_or_else(missing)?;
            if c.inputs == 0 || c.outputs == 0 {
                return Err(format!("{}: needs both input and output", self.name()));
            }
            return Ok(Devices { input: c.clone(), output: c.clone() });
        }
        if self.vid == 0 {
            return Err(missing());
        }
        let mine: Vec<&Card> = cards.iter().filter(|c| c.usb && c.vid == self.vid && c.pid == self.pid).collect();
        if let Some(c) = mine.iter().find(|c| c.inputs > 0 && c.outputs > 0) {
            return Ok(Devices { input: (*c).clone(), output: (*c).clone() });
        }
        let input = mine.iter().find(|c| c.inputs > 0);
        let output = mine.iter().find(|c| c.outputs > 0);
        match (input, output) {
            (Some(i), Some(o)) => Ok(Devices { input: (*i).clone(), output: (*o).clone() }),
            (None, None) => Err(missing()),
            (None, _) => Err(format!("{} has no input on this computer", self.name())),
            (_, None) => Err(format!("{} has no output on this computer", self.name())),
        }
    }

    /// Looks the devices up now.
    pub fn find(&self) -> Result<Devices, String> {
        self.pick(&cards()?)
    }

    /// Finds and opens the card (blocking: a few CoreAudio calls).
    pub fn open_now(&self) -> Result<CardEndpoint, String> {
        let d = self.find()?;
        open_devices(&d)
    }
}

fn open_devices(d: &Devices) -> Result<CardEndpoint, String> {
    #[cfg(target_os = "macos")]
    return mac::open(d);
    #[cfg(windows)]
    return win::open(d);
    #[cfg(target_os = "android")]
    return android::open(d);
    #[cfg(not(any(target_os = "macos", windows, target_os = "android")))]
    {
        let _ = d;
        Err("sound cards are not supported on this system".into())
    }
}

impl Source for HostCard {
    fn name(&self) -> String {
        match &self.id {
            Some(id) => format!("sound card {id}"),
            None => format!("the module's USB sound card ({:04x}:{:04x})", self.vid, self.pid),
        }
    }

    fn open(&self) -> BoxFuture<'_, Result<Box<dyn Endpoint>, Error>> {
        let me = self.clone();
        Box::pin(async move {
            let r = tokio::task::spawn_blocking(move || me.open_now())
                .await
                .map_err(|e| Error::Io(io::Error::other(e.to_string())))?;
            match r {
                Ok(ep) => Ok(Box::new(ep) as Box<dyn Endpoint>),
                Err(why) => Err(Error::Io(io::Error::other(why))),
            }
        })
    }
}

/// The module's card by its USB ids, shaped for `modemist_cap::CardSource`.
pub fn source(vid: u16, pid: u16) -> Arc<dyn Source> {
    Arc::new(HostCard::usb(vid, pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, inputs: u32, outputs: u32, ids: Option<(u16, u16)>) -> Card {
        let (vid, pid) = ids.unwrap_or((0, 0));
        Card { id: id.into(), name: id.into(), inputs, outputs, usb: ids.is_some(), vid, pid, ..Card::default() }
    }

    #[test]
    fn model_ids() {
        assert_eq!(usb_ids("Baiwang:2C7C:0125"), Some((0x2c7c, 0x0125)));
        assert_eq!(usb_ids("RM500Q-GL:2c7c:800"), Some((0x2c7c, 0x0800)));
        assert_eq!(usb_ids("AppleUSBAudioEngine:BAIWANG:Baiwang:1100000:2"), None);
        assert_eq!(usb_ids("2C7C:0125"), None, "no product before the ids");
        assert_eq!(usb_ids(""), None);
    }

    #[test]
    fn windows_device_paths() {
        let p = r"{2}.\\?\usb#vid_2c7c&pid_0125&mi_02#7&1a2b3c4d&0&0002#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\global";
        assert_eq!(usb_ids_in_path(p), Some((0x2c7c, 0x0125)));
        assert_eq!(usb_ids_in_path(r"{2}.\\?\USB#VID_2C7C&PID_0800&MI_04#x"), Some((0x2c7c, 0x0800)));
        assert_eq!(usb_ids_in_path(r"USB\VID_2C7C&PID_0801&MI_04\x"), Some((0x2c7c, 0x0801)));
        assert_eq!(usb_ids_in_path(r"{2}.\\?\hdaudio#func_01&ven_10ec&dev_0256#x"), None);
        assert_eq!(usb_ids_in_path("usb#vid_zz"), None);
        assert_eq!(usb_ids_in_path(""), None);
    }

    #[test]
    fn picking() {
        let built_in = card("BuiltIn", 1, 2, None);
        // QDC507 on macOS: input and output are two devices
        let split = [built_in.clone(), card("AC", 1, 0, Some((0x2c7c, 0x0125))), card("AS", 0, 1, Some((0x2c7c, 0x0125)))];
        let d = HostCard::usb(0x2c7c, 0x0125).pick(&split).unwrap();
        assert_eq!((d.input.id.as_str(), d.output.id.as_str()), ("AC", "AS"));
        // one device both ways wins
        let both = [card("AS", 0, 1, Some((0x2c7c, 0x0800))), card("Both", 1, 1, Some((0x2c7c, 0x0800)))];
        let d = HostCard::usb(0x2c7c, 0x0800).pick(&both).unwrap();
        assert_eq!((d.input.id.as_str(), d.output.id.as_str()), ("Both", "Both"));
        // missing, half there, picked by id
        let e = HostCard::usb(0x2c7c, 0x0801).pick(&split).unwrap_err();
        assert!(e.contains("(2c7c:0801) is not among"), "{e}");
        let e = HostCard::usb(0x2c7c, 0x0125).pick(&split[2..]).unwrap_err();
        assert!(e.contains("no input"), "{e}");
        assert!(HostCard::usb(0, 0).pick(&split).is_err());
        assert_eq!(HostCard::by_id("BuiltIn").pick(&split).unwrap().output, built_in);
        assert!(HostCard::by_id("AC").pick(&split).unwrap_err().contains("both"));
        assert_eq!(source(0x2c7c, 0x0125).name(), "the module's USB sound card (2c7c:0125)");
    }
}
