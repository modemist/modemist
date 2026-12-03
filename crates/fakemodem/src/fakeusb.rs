//! A fake USB bus with fake modules on it, for the host's tests and for
//! developing without hardware (a port of the Go `fakeusb` package).
//! Modules can be unplugged and plugged in again under a new address, as a
//! restart does.
//!
//! The bus knows nothing about the host's scanner types: it lists
//! [`FakeDevice`]s and opens them as byte streams served by the modem.
//! [`FakeBus::open`] and [`FakeBus::reboot_on_command`]'s restarts spawn
//! Tokio tasks, so they need a Tokio runtime.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use tokio::io::DuplexStream;
use tokio::task::AbortHandle;

use crate::Modem;

/// The size of each direction's buffer of an opened connection.
const PIPE_BUFFER: usize = 64 * 1024;

/// A device on the bus, as a scan would list it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FakeDevice {
    /// The USB address, "001.004".
    pub key: String,
    pub vid: u16,
    pub pid: u16,
    pub name: String,
}

impl FakeDevice {
    /// A port name for the device: "fake:001.004".
    pub fn port(&self) -> String {
        format!("fake:{}", self.key)
    }
}

struct Dev {
    info: FakeDevice,
    modem: Option<Modem>,
    conns: Vec<AbortHandle>,
}

struct BusState {
    devs: HashMap<String, Dev>,
    failing: HashMap<String, (io::ErrorKind, String)>,
    next: u32, // next USB address
}

struct BusInner {
    st: Mutex<BusState>,
}

/// A fake USB bus. Clones share the same bus.
#[derive(Clone)]
pub struct FakeBus {
    inner: Arc<BusInner>,
}

impl Default for FakeBus {
    fn default() -> Self {
        FakeBus::new()
    }
}

impl std::fmt::Debug for FakeBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeBus")
            .field("devices", &self.devices())
            .finish()
    }
}

impl FakeBus {
    /// An empty bus; the first module plugged in gets address 001.004.
    pub fn new() -> FakeBus {
        FakeBus {
            inner: Arc::new(BusInner {
                st: Mutex::new(BusState {
                    devs: HashMap::new(),
                    failing: HashMap::new(),
                    next: 4,
                }),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BusState> {
        self.inner.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a module at the next free address and returns its key.
    pub fn plug(&self, m: &Modem) -> String {
        let key = {
            let mut st = self.lock();
            let key = format!("001.{:03}", st.next);
            st.next += 1;
            key
        };
        self.plug_at(&key, m);
        key
    }

    /// Adds a module under a given key, with the VID/PID its USB mode
    /// implies ([`Modem::usb_id`]).
    pub fn plug_at(&self, key: &str, m: &Modem) {
        let (vid, pid) = m.usb_id();
        let info = FakeDevice {
            key: key.to_string(),
            vid,
            pid,
            name: "Fake RM520N".into(),
        };
        self.lock().devs.insert(
            key.to_string(),
            Dev {
                info,
                modem: Some(m.clone()),
                conns: Vec::new(),
            },
        );
    }

    /// Adds a device that has no fake modem behind it (e.g. one in flashing
    /// mode); opening it fails with `NotFound`.
    pub fn plug_device(&self, d: FakeDevice) {
        self.lock().devs.insert(
            d.key.clone(),
            Dev {
                info: d,
                modem: None,
                conns: Vec::new(),
            },
        );
    }

    /// Removes a device and breaks its open connections (their reads end,
    /// their writes fail). Returns the modem that was behind it.
    pub fn unplug(&self, key: &str) -> Option<Modem> {
        let d = self.lock().devs.remove(key)?;
        for c in &d.conns {
            c.abort();
        }
        d.modem
    }

    /// Makes opening `key` fail with this error (`None` clears it), as when
    /// another program holds the port.
    pub fn fail(&self, key: &str, err: Option<io::Error>) {
        let mut st = self.lock();
        match err {
            Some(e) => {
                st.failing
                    .insert(key.to_string(), (e.kind(), e.to_string()));
            }
            None => {
                st.failing.remove(key);
            }
        }
    }

    /// Makes the modem's restart commands (AT+CFUN=1,1 and AT+CFUN=15)
    /// unplug it (50 ms after the OK) and plug it in again under a new
    /// address after `downtime`, keeping its settings, like a real module on
    /// USB. It comes back with the product ID of its new USB mode.
    pub fn reboot_on_command(&self, m: &Modem, downtime: Duration) {
        let bus: Weak<BusInner> = Arc::downgrade(&self.inner);
        let modem = m.downgrade();
        m.on_reboot(move || {
            let (Some(inner), Some(m)) = (bus.upgrade(), Modem::upgrade(&modem)) else {
                return;
            };
            let bus = FakeBus { inner };
            let Some(key) = bus.key_of(&m) else {
                return;
            };
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await; // let the OK go out first
                bus.unplug(&key);
                tokio::time::sleep(downtime).await;
                m.boot();
                bus.plug(&m);
            });
        });
    }

    fn key_of(&self, m: &Modem) -> Option<String> {
        let st = self.lock();
        let mut keys: Vec<&String> = st
            .devs
            .iter()
            .filter(|(_, d)| d.modem.as_ref().is_some_and(|x| x.same(m)))
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        keys.last().map(|k| k.to_string())
    }

    /// The devices on the bus, sorted by key.
    pub fn devices(&self) -> Vec<FakeDevice> {
        let mut out: Vec<FakeDevice> = self.lock().devs.values().map(|d| d.info.clone()).collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }

    /// The modem behind a key, if any.
    pub fn modem(&self, key: &str) -> Option<Modem> {
        self.lock().devs.get(key).and_then(|d| d.modem.clone())
    }

    /// Opens a device as a byte stream served by its modem (the modem's
    /// unsolicited lines go to the stream opened last).
    pub fn open(&self, key: &str) -> io::Result<DuplexStream> {
        let mut st = self.lock();
        if let Some((kind, msg)) = st.failing.get(key) {
            return Err(io::Error::new(*kind, msg.clone()));
        }
        let Some(d) = st.devs.get_mut(key) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("fake:{key}: no such device"),
            ));
        };
        let Some(m) = d.modem.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("fake:{key}: no modem behind this device"),
            ));
        };
        let (client, server) = tokio::io::duplex(PIPE_BUFFER);
        d.conns.retain(|h| !h.is_finished());
        let h = tokio::spawn(async move {
            let _ = m.serve(server).await;
        });
        d.conns.push(h.abort_handle());
        Ok(client)
    }
}

/// A fake RM520N with this IMEI.
pub fn with_imei(imei: &str) -> Modem {
    let m = Modem::new();
    m.set("AT+CGSN", [imei, "OK"]);
    m
}
