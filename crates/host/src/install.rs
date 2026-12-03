//! Installing the capability into a module (`docs/cap-api-v1.md` §5.5, §7):
//! over the module's ADB interface, push `modemist-cap`, the pairing secret
//! and a start script, then start it. The script restarts the program when
//! it stops and finds the module's own USB network address at run time.
//!
//! What differs per firmware (the AT device inside the module, the network
//! interface, how to start at boot) is in [`Plan`]; the defaults fit
//! Qualcomm modules with Quectel firmware. Starting at boot is not set up
//! unless the plan says how (it depends on the firmware and has to be
//! found on the module first).

use std::time::Duration;

use modemist_adb::Adb;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite};

/// Where and how the capability runs inside a module.
#[derive(Clone, Debug)]
pub struct Plan {
    /// A writable directory that survives restarts.
    pub dir: String,
    /// The AT device inside the module.
    pub at: String,
    /// The interface that carries the module's USB network address.
    pub iface: String,
    pub port: u16,
    /// Shell commands that make the script start at boot; None = not known
    /// for this firmware yet.
    pub autostart: Option<String>,
}

impl Default for Plan {
    fn default() -> Plan {
        Plan { dir: "/data/modemist".into(), at: "/dev/smd8".into(), iface: "bridge0".into(), port: 7280, autostart: None }
    }
}

/// What the installation did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    /// `uname -m` of the module.
    pub arch: String,
    pub dir: String,
    pub bytes: usize,
    pub started: bool,
    pub autostart: bool,
    /// Steps as they happened, for the page.
    pub steps: Vec<String>,
}

/// The start script: waits for the module's address, runs the capability,
/// restarts it when it stops.
pub fn run_script(p: &Plan) -> String {
    format!(
        r#"#!/bin/sh
# Modemist capability, installed by the Modemist app. Restarts the program
# when it stops; finds the module's USB network address at run time.
cd "$(dirname "$0")"
[ -f ./modemist.env ] && . ./modemist.env
AT=${{AT:-{at}}}
IFACE=${{IFACE:-{iface}}}
PORT=${{PORT:-{port}}}
echo $$ > run.pid
while true; do
  IP=$(ip -4 addr show "$IFACE" 2>/dev/null | sed -n 's/.*inet \([0-9.]*\).*/\1/p' | head -n 1)
  if [ -n "$IP" ]; then
    ./modemist-cap --at "$AT" --listen "$IP:$PORT" --data "$PWD" >> log.txt 2>&1
    tail -c 65536 log.txt > log.old 2>/dev/null && mv log.old log.txt
  fi
  sleep 5
done
"#,
        at = p.at,
        iface = p.iface,
        port = p.port
    )
}

fn text(b: Vec<u8>) -> String {
    String::from_utf8_lossy(&b).trim().to_string()
}

/// Installs and starts the capability over an ADB connection.
pub async fn install<S: AsyncRead + AsyncWrite + Unpin>(
    adb: &mut Adb<S>,
    plan: &Plan,
    binary: &[u8],
    secret: &str,
) -> Result<Report, String> {
    let e = |w: &str, err: modemist_adb::Error| format!("{w}: {err}");
    let mut rep = Report { dir: plan.dir.clone(), bytes: binary.len(), ..Default::default() };
    rep.arch = text(adb.shell("uname -m").await.map_err(|x| e("uname", x))?);
    rep.steps.push(format!("module: {}", rep.arch));
    if !(rep.arch.starts_with("armv7") || rep.arch.starts_with("armv8") || rep.arch == "aarch64") {
        return Err(format!("this module runs {}; Modemist is built for 32-bit ARM (armv7)", rep.arch));
    }
    let d = &plan.dir;
    adb.shell(&format!("mkdir -p {d}")).await.map_err(|x| e("mkdir", x))?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs() as u32).unwrap_or(0);
    // The new program goes next to the running one and replaces it in one
    // rename, so a failed push leaves the old one working.
    adb.push(binary, &format!("{d}/modemist-cap.new"), 0o755, now).await.map_err(|x| e("copy the program", x))?;
    adb.shell(&format!("mv -f {d}/modemist-cap.new {d}/modemist-cap")).await.map_err(|x| e("rename", x))?;
    rep.steps.push(format!("copied modemist-cap ({} KB) to {d}", binary.len() / 1024));
    adb.push(secret.as_bytes(), &format!("{d}/secret"), 0o600, now).await.map_err(|x| e("pairing secret", x))?;
    let env = format!("AT={}\nIFACE={}\nPORT={}\n", plan.at, plan.iface, plan.port);
    adb.push(env.as_bytes(), &format!("{d}/modemist.env"), 0o644, now).await.map_err(|x| e("settings", x))?;
    adb.push(run_script(plan).as_bytes(), &format!("{d}/run.sh"), 0o755, now).await.map_err(|x| e("start script", x))?;
    rep.steps.push("wrote the pairing secret and the start script".into());
    // Stop an older copy (its script and the program), then start.
    adb.shell(&format!(
        "[ -f {d}/run.pid ] && kill $(cat {d}/run.pid) 2>/dev/null; killall modemist-cap 2>/dev/null; true"
    ))
    .await
    .map_err(|x| e("stop the old copy", x))?;
    adb.shell(&format!("cd {d} && nohup sh ./run.sh >/dev/null 2>&1 </dev/null &")).await.map_err(|x| e("start", x))?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ps = text(adb.shell("ps 2>/dev/null || ps -ef").await.map_err(|x| e("ps", x))?);
    rep.started = ps.contains("run.sh") || ps.contains("modemist-cap");
    rep.steps.push(if rep.started { "started".into() } else { "start command sent (not seen in ps yet)".into() });
    if let Some(cmd) = &plan.autostart {
        adb.shell(cmd).await.map_err(|x| e("start at boot", x))?;
        rep.autostart = true;
        rep.steps.push("set to start at boot".into());
    } else {
        rep.steps.push("starting at boot is not set up for this firmware yet: after the module restarts, install again".into());
    }
    Ok(rep)
}

/// The ADB interface of a USB device (class ff/42/01), if its current USB
/// mode has one.
pub fn adb_interface(itfs: &[crate::usb::Interface]) -> Option<u8> {
    itfs.iter().find(|i| i.is_adb()).map(|i| i.number)
}

/// A random pairing secret (32 bytes, hex).
pub fn new_secret() -> String {
    let mut b = [0u8; 32];
    if getrandom(&mut b).is_err() {
        // Not expected; fall back to time and address entropy.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        for (i, x) in b.iter_mut().enumerate() {
            *x = ((t >> (i % 16 * 8)) as u8) ^ (i as u8).wrapping_mul(151);
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn getrandom(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use modemist_adb::mock;

    #[tokio::test]
    async fn installs_and_starts() {
        let st = mock::Shared::default();
        st.lock().unwrap().answers = vec![("uname -m".into(), "armv7l\n".into()), ("ps".into(), "  812 root  sh ./run.sh\n".into())];
        let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
        let bin = vec![0x7fu8; 300_000];
        let secret = new_secret();
        assert_eq!(secret.len(), 64);
        let rep = install(&mut adb, &Plan::default(), &bin, &secret).await.unwrap();
        assert!(rep.started);
        assert!(!rep.autostart);
        let g = st.lock().unwrap();
        assert_eq!(g.files["/data/modemist/modemist-cap.new"].0.len(), 300_000);
        assert_eq!(g.files["/data/modemist/modemist-cap.new"].1, 0o755);
        assert_eq!(g.files["/data/modemist/secret"].0, secret.as_bytes());
        assert_eq!(g.files["/data/modemist/secret"].1, 0o600);
        let script = String::from_utf8(g.files["/data/modemist/run.sh"].0.clone()).unwrap();
        assert!(script.contains("--listen \"$IP:$PORT\"") && script.contains("AT=${AT:-/dev/smd8}"), "{script}");
        assert!(g.shell.iter().any(|c| c.starts_with("mv -f /data/modemist/modemist-cap.new")));
        assert!(g.shell.iter().any(|c| c.contains("nohup sh ./run.sh")));
    }

    #[tokio::test]
    async fn refuses_other_architectures() {
        let st = mock::Shared::default();
        st.lock().unwrap().answers = vec![("uname -m".into(), "mips\n".into())];
        let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
        let err = install(&mut adb, &Plan::default(), b"x", "s").await.unwrap_err();
        assert!(err.contains("mips"));
        assert!(st.lock().unwrap().files.is_empty(), "nothing copied");
    }

    #[test]
    fn finds_adb() {
        let itf = |number, class, subclass, protocol| crate::usb::Interface { number, class, subclass, protocol };
        assert_eq!(adb_interface(&[itf(0, 0xff, 0xff, 0x30), itf(5, 0xff, 0x42, 0x01)]), Some(5));
        assert_eq!(adb_interface(&[itf(0, 0xff, 0xff, 0x30)]), None);
    }
}

#[cfg(test)]
mod script_tests {
    /// `MODEMIST_WRITE_SCRIPT=path cargo test -p modemist-host write_script`
    /// writes the start script for trying it in a shell.
    #[test]
    fn write_script() {
        if let Some(p) = std::env::var_os("MODEMIST_WRITE_SCRIPT") {
            let plan = super::Plan { at: "/dev/smd11".into(), ..Default::default() };
            std::fs::write(p, super::run_script(&plan)).unwrap();
        }
    }
}

/// Modules this computer installed the capability into, with their pairing
/// secrets (`<config dir>/installed.json`, readable by the owner only).
#[derive(Default)]
pub struct Installed {
    path: Option<std::path::PathBuf>,
    map: std::sync::Mutex<std::collections::BTreeMap<String, Entry>>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub secret: String,
    pub installed_at: String,
}

impl Installed {
    /// Kept in memory only.
    pub fn memory() -> Installed {
        Installed::default()
    }

    pub fn open(path: std::path::PathBuf) -> Installed {
        let map = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Installed { path: Some(path), map: std::sync::Mutex::new(map) }
    }

    pub fn get(&self, id: &str) -> Option<Entry> {
        self.map.lock().unwrap().get(id).cloned()
    }

    pub fn put(&self, id: &str, e: Entry) -> std::io::Result<()> {
        let mut m = self.map.lock().unwrap();
        m.insert(id.to_string(), e);
        if let Some(p) = &self.path {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            let tmp = p.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&*m).unwrap_or_default())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(tmp, p)?;
        }
        Ok(())
    }
}
