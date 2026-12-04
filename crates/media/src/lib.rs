//! Call sound between a module and the web page (a port of the Go `media`
//! package; the host sound cards are in `modemist-soundcard`).
//!
//! The module's side is an [`Endpoint`] (a raw byte stream, a test
//! loopback, or a sound card the app opens) and the page's side is one
//! WebRTC connection per module ([`Session`]). Sound is 8 kHz mono 16-bit in
//! 20 ms frames; on the wire it is G.711 μ-law (PCMU), which every browser
//! speaks, so no codec library is needed. Echo cancellation is the
//! browser's (the page asks for it with `getUserMedia`).
//!
//! WebRTC is [str0m](https://docs.rs/str0m) (sans-IO); this crate runs its
//! UDP loop on tokio. Crypto: feature `rust-crypto` (default) or `aws-lc`.
//! With either, str0m's DTLS library (dimpl) is built with its `rcgen`
//! feature, which turns on aws-lc, so aws-lc is linked in both cases; with
//! `rust-crypto` the DTLS handshake still prefers aws-lc and only SRTP and
//! the STUN hashes are pure Rust.

#![forbid(unsafe_code)]

mod loopback;
mod stream;
mod ulaw;
#[cfg(feature = "webrtc")]
mod webrtc;

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;

pub use loopback::{LoopEndpoint, Loopback};
pub use stream::{Stream, StreamEndpoint};
pub use ulaw::{decode_ulaw, encode_ulaw, ulaw_decode, ulaw_encode};
#[cfg(feature = "webrtc")]
pub use webrtc::{Api, Options, Session, Stats};

/// Samples per second.
pub const RATE: u32 = 8000;
/// Samples in one 20 ms frame.
pub const FRAME_SAMPLES: usize = 160;
/// One frame as raw S16LE bytes (the sound stream's unit).
pub const FRAME_BYTES: usize = FRAME_SAMPLES * 2;
/// The length of one frame.
pub const FRAME_DURATION: std::time::Duration = std::time::Duration::from_millis(20);

/// One 20 ms frame of 8 kHz mono samples.
pub type Frame = [i16; FRAME_SAMPLES];

/// A boxed future, so the traits below can be used as `dyn` objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The module's side of an active call. Methods take `&self`: one task
/// reads (it sets the pace) while another writes.
pub trait Endpoint: Send + Sync {
    /// Fills `buf` with the far end's voice; waits until a frame is ready,
    /// so it sets the pace (one frame per 20 ms, like a sound card).
    fn read_frame<'a>(&'a self, buf: &'a mut Frame) -> BoxFuture<'a, Result<(), Error>>;
    /// Hands our voice to the module; never waits (a frame that does not
    /// fit is dropped).
    fn write_frame(&self, frame: &Frame);
    /// Stops the endpoint; a pending or later `read_frame` fails.
    fn close(&self);
    /// Drops the far end's frames read ahead and not taken yet: an endpoint
    /// opened when the call started ringing holds up to half a second of
    /// them by the time the call is answered.
    fn discard_queued(&self) {}
}

/// Opens the [`Endpoint`] when a call is answered.
pub trait Source: Send + Sync {
    /// Shown in [`Stats::source`].
    fn name(&self) -> String;
    fn open(&self) -> BoxFuture<'_, Result<Box<dyn Endpoint>, Error>>;
}

/// What can go wrong.
#[derive(Debug)]
pub enum Error {
    /// The page's offer cannot be used (the API answers 400).
    BadOffer(String),
    /// Nothing can carry this module's call sound here.
    NoSource,
    /// A sound stream spec that is not `tcp://host:port` or a file path.
    BadSpec(String),
    /// The sound stream ended.
    Ended,
    /// The endpoint or session was closed.
    Closed,
    /// WebRTC setup failed (not the offer's fault).
    Rtc(String),
    Io(io::Error),
}

impl Error {
    /// Whether this is the page's fault (HTTP 400).
    pub fn is_bad_offer(&self) -> bool {
        matches!(self, Error::BadOffer(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadOffer(why) => write!(f, "bad WebRTC offer: {why}"),
            Error::NoSource => f.write_str("no call sound source for this module on this computer"),
            Error::BadSpec(spec) => write!(f, "sound stream {spec:?}: use tcp://host:port or a file path"),
            Error::Ended => f.write_str("the sound stream ended"),
            Error::Closed => f.write_str("closed"),
            Error::Rtc(why) => write!(f, "WebRTC: {why}"),
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}
