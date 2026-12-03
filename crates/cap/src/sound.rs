//! The page's sound connection (WebRTC, PCMU 8 kHz) for this module. While
//! a call is answered and a page is connected, the sound source (§2.2) is
//! attached to it. A port of the Go `device/sound.go` without the relay to
//! a module-resident copy (the app's job now) and without host sound cards.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use modemist_media::{Api, Options, Session, Source};

use crate::calls::{ACTIVE, SoundInfo};
use crate::error::{Error, Result};
use crate::manager::{Inner, lock};

/// The call sound's sources and the page's connection.
pub(crate) struct SoundState {
    source: Option<Arc<dyn Source>>,
    ips: Vec<IpAddr>,
    api: Mutex<Option<Api>>,
    sess: Mutex<Option<Arc<Session>>>,
    err: Mutex<String>,
    /// One sync at a time.
    sync: tokio::sync::Mutex<()>,
}

impl SoundState {
    pub(crate) fn new(source: Option<Arc<dyn Source>>, ips: Vec<IpAddr>) -> SoundState {
        SoundState {
            source,
            ips,
            api: Mutex::new(None),
            sess: Mutex::new(None),
            err: Mutex::new(String::new()),
            sync: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) fn has_source(&self) -> bool {
        self.source.is_some()
    }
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
        lock(&self.sound.err).clear();
        if let Some(old) = old {
            old.close();
        }
        let me = self.clone();
        let closed = sess.closed();
        let watched = sess.clone();
        tokio::spawn(async move {
            closed.await;
            let mut cur = lock(&me.sound.sess);
            if cur.as_ref().is_some_and(|s| Arc::ptr_eq(s, &watched)) {
                *cur = None;
            }
        });
        self.sync_sound().await;
        Ok(answer)
    }

    /// Ends the page's sound connection.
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
        if lock(&self.sound.sess).is_none() {
            return;
        }
        let Some(me) = self.me.get().and_then(std::sync::Weak::upgrade) else { return };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { me.sync_sound().await });
        }
    }

    /// Attaches the call's sound while a call is answered and a page is
    /// connected, and detaches it otherwise.
    pub(crate) async fn sync_sound(&self) {
        let _one = self.sound.sync.lock().await;
        let Some(sess) = lock(&self.sound.sess).clone() else { return };
        let active = self.call_snapshot().status == ACTIVE;
        let attached = sess.stats().attached;
        if active && !attached {
            let opened = match &self.sound.source {
                None => Err(modemist_media::Error::NoSource),
                Some(src) => src.open().await.map(|ep| (ep, src.name())),
            };
            match opened {
                Ok((ep, name)) => {
                    lock(&self.sound.err).clear();
                    sess.attach(ep, name);
                }
                Err(e) => {
                    self.log(format!("sound: {e}"));
                    *lock(&self.sound.err) = e.to_string();
                }
            }
        } else if !active && attached {
            sess.detach();
        }
    }
}
