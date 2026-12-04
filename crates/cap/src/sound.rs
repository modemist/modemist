//! The page's sound connection (WebRTC, PCMU 8 kHz) for this module, and
//! the call's sound source (§2.2).
//!
//! The source is opened as soon as a call starts ringing or dialling, not
//! when it is answered: on the module's side routing the call's sound can
//! take seconds (the start of the first answered call was silent before;
//! SimHolder routes at the ring too). It stays open until the call ends, so
//! a page that reconnects during the call does not tear the module's route
//! down. While the call is answered and a page is connected, the source is
//! attached to the page's connection.
//!
//! A port of the Go `device/sound.go` without the relay to a module-resident
//! copy (the app's job now).

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use modemist_media::{Api, BoxFuture, Endpoint, Frame, Options, Session, Source};

use crate::CardSource;
use crate::audio::{MODULE_READY, on_usb_card};
use crate::calls::{ACTIVE, HELD, IDLE, SoundInfo};
use crate::error::{Error, Result};
use crate::manager::{Inner, lock};

/// The call sound's sources and the page's connection.
pub(crate) struct SoundState {
    /// A fixed source (the module's sound stream; fake modules' loopback).
    source: Option<Arc<dyn Source>>,
    /// Finds the module's USB sound card on this computer (the app).
    card: Option<CardSource>,
    ips: Vec<IpAddr>,
    api: Mutex<Option<Api>>,
    sess: Mutex<Option<Arc<Session>>>,
    /// The source opened for the call in progress.
    call: Mutex<Option<CallSound>>,
    err: Mutex<String>,
    /// One sync at a time.
    sync: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
struct CallSound {
    ep: Arc<dyn Endpoint>,
    name: String,
}

impl SoundState {
    pub(crate) fn new(source: Option<Arc<dyn Source>>, card: Option<CardSource>, ips: Vec<IpAddr>) -> SoundState {
        SoundState {
            source,
            card,
            ips,
            api: Mutex::new(None),
            sess: Mutex::new(None),
            call: Mutex::new(None),
            err: Mutex::new(String::new()),
            sync: tokio::sync::Mutex::new(()),
        }
    }

    /// A fixed source (inside a module: the sound stream).
    pub(crate) fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// The module's USB sound card can be opened here.
    pub(crate) fn has_card(&self) -> bool {
        self.card.is_some()
    }

    /// `info.abilities.sound`: this capability can carry call sound (a
    /// card needs the module's audio to be ready on it as well).
    pub(crate) fn can_carry(&self) -> bool {
        self.source.is_some() || self.card.is_some()
    }
}

/// The call's endpoint as the page's connection sees it: closing it there
/// (page gone, connection replaced, call no longer answered) leaves it open;
/// the capability closes it when the call ends.
struct Lent(Arc<dyn Endpoint>);

impl Endpoint for Lent {
    fn read_frame<'a>(&'a self, buf: &'a mut Frame) -> BoxFuture<'a, std::result::Result<(), modemist_media::Error>> {
        self.0.read_frame(buf)
    }

    fn write_frame(&self, frame: &Frame) {
        self.0.write_frame(frame)
    }

    fn close(&self) {}
}

impl Inner {
    /// Answers the page's WebRTC offer; a connection already open is
    /// replaced. While a call is answered, its sound flows.
    pub(crate) async fn open_sound(self: &Arc<Self>, offer: &str) -> Result<String> {
        let api = {
            let mut a = lock(&self.sound.api);
            if a.is_none() {
                *a = Some(Api::new(Options { ips: self.sound.ips.clone() }).map_err(|e| Error::Module(e.to_string()))?);
            }
            a.clone().expect("set above")
        };
        let (sess, answer) = api.answer(offer).await.map_err(|e| {
            if e.is_bad_offer() { Error::BadRequest(e.to_string()) } else { Error::Module(e.to_string()) }
        })?;
        let sess = Arc::new(sess);
        let old = lock(&self.sound.sess).replace(sess.clone());
        lock(&self.sound.err).clear(); // the sync below tries again
        self.log(if old.is_some() { "sound: page connected (replaces the open connection)" } else { "sound: page connected" });
        if let Some(old) = old {
            old.close();
        }
        let me = self.clone();
        let closed = sess.closed();
        let watched = sess.clone();
        let since = std::time::Instant::now();
        tokio::spawn(async move {
            closed.await;
            let st = watched.stats();
            me.log(format!(
                "sound: page connection {} after {} s: {} frames to the page, {} from it",
                st.state,
                since.elapsed().as_secs(),
                st.down,
                st.up
            ));
            let mut cur = lock(&me.sound.sess);
            if cur.as_ref().is_some_and(|s| Arc::ptr_eq(s, &watched)) {
                *cur = None;
            }
        });
        self.sync_sound().await;
        Ok(answer)
    }

    /// Ends the page's sound connection (the call's source stays open
    /// until the call ends).
    pub(crate) fn close_sound(&self) {
        if let Some(s) = lock(&self.sound.sess).take() {
            s.close();
        }
    }

    pub(crate) fn sound_info(&self) -> SoundInfo {
        let mut out = SoundInfo { error: lock(&self.sound.err).clone(), ..SoundInfo::default() };
        if let Some(s) = lock(&self.sound.sess).as_ref() {
            out.connected = true;
            out.stats = serde_json::to_value(s.stats()).ok();
        }
        out
    }

    /// Runs [`Inner::sync_sound`] soon (from code that holds no Arc).
    pub(crate) fn sync_sound_soon(&self) {
        if !self.sound.can_carry() && lock(&self.sound.sess).is_none() && lock(&self.sound.call).is_none() {
            return;
        }
        let Some(me) = self.me.get().and_then(std::sync::Weak::upgrade) else { return };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { me.sync_sound().await });
        }
    }

    /// What carries this module's call sound here.
    fn call_source(&self) -> std::result::Result<Arc<dyn Source>, String> {
        if let Some(s) = &self.sound.source {
            return Ok(s.clone());
        }
        let Some(card) = &self.sound.card else { return Err(modemist_media::Error::NoSource.to_string()) };
        let a = self.audio_status();
        if a.state != MODULE_READY {
            let why = if a.reason.is_empty() { a.state } else { a.reason };
            return Err(format!("the module's call audio is not ready: {why}"));
        }
        if !on_usb_card(&a.template) {
            return Err(modemist_media::Error::NoSource.to_string());
        }
        match self.state().device {
            Some(d) if d.vid != 0 => Ok(card(d.vid, d.pid)),
            _ => Err("the module's USB ids are not known, so its sound card cannot be found".into()),
        }
    }

    /// Opens the call's source while a call is in progress (from the ring
    /// or the dial on) and closes it when the call is over; attaches it to
    /// the page's connection while the call is answered.
    pub(crate) async fn sync_sound(&self) {
        let _one = self.sound.sync.lock().await;
        let status = self.call_snapshot().status;
        let sess = lock(&self.sound.sess).clone();
        if status == IDLE {
            if let Some(s) = &sess {
                s.detach();
            }
            if let Some(c) = lock(&self.sound.call).take() {
                c.ep.close();
            }
            return;
        }
        let have = lock(&self.sound.call).is_some();
        if !have {
            let opened = match self.call_source() {
                Err(why) => Err(why),
                Ok(src) => src.open().await.map(|ep| CallSound { ep: Arc::from(ep), name: src.name() }).map_err(|e| e.to_string()),
            };
            match opened {
                Ok(c) => {
                    if self.call_snapshot().status == IDLE {
                        c.ep.close(); // over while it opened
                        return;
                    }
                    lock(&self.sound.err).clear();
                    *lock(&self.sound.call) = Some(c);
                }
                Err(why) => {
                    if *lock(&self.sound.err) != why {
                        self.log(format!("sound: {why}"));
                    }
                    *lock(&self.sound.err) = why;
                }
            }
        }
        let Some(sess) = sess else { return };
        let attached = sess.stats().attached;
        // on hold the call stays connected to the page (no re-attach on resume)
        let talking = status == ACTIVE || status == HELD;
        if talking && !attached {
            let call = lock(&self.sound.call).clone();
            if let Some(c) = call {
                c.ep.discard_queued(); // what it heard while ringing
                sess.attach(Box::new(Lent(c.ep)), c.name);
            }
        } else if !talking && attached {
            sess.detach();
        }
    }
}
