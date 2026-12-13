//! Installing the capability into a module (`docs/cap-api-v1.md` §5.5, §7):
//! over the module's ADB interface, push `modemist-cap`, the pairing secret
//! and a start script, then start it. The script restarts the program when
//! it stops and finds the module's own USB network address at run time.
//!
//! What differs per firmware (the AT device inside the module, the network
//! interface, how to start at boot) is in [`Plan`]; the defaults fit
//! Qualcomm modules with Quectel firmware. A boot script is always copied
//! next to the program; it is hooked into the firmware's boot only when the
//! plan says how (it depends on the firmware and has to be found on the
//! module first).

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
    /// The interface that carries the module's USB network address, or
    /// several separated by spaces, tried in order (it moves with the USB
    /// mode on some firmware: FM650 NCM sipa_usb0, ECM the bridge tether).
    pub iface: String,
    pub port: u16,
    /// Shell commands the start script runs first, e.g. stopping a vendor
    /// daemon that holds the AT channel (DJI QDC507: `quectel-uart-ddp`
    /// bridges the main UART to /dev/smd9).
    pub prepare: Option<String>,
    /// Extra flags for `modemist-cap` (e.g. `--keep-in-module`).
    pub flags: String,
    /// Shell commands that make the script start at boot; None = not known
    /// for this firmware yet.
    pub autostart: Option<String>,
    /// Files from the app's module kit, copied in with the capability.
    pub files: Vec<modemist_profile::InstallFile>,
    /// The call sound inside the module (prepared and served at every start).
    pub sound: Option<modemist_profile::Sound>,
}

impl Plan {
    /// The plan a module profile describes (`install:`), defaults filled in.
    pub fn from_profile(i: modemist_profile::Install) -> Plan {
        let d = Plan::default();
        let or = |v: String, def: String| if v.is_empty() { def } else { v };
        let some = |v: String| (!v.is_empty()).then_some(v);
        Plan {
            dir: or(i.dir, d.dir),
            at: or(i.at, d.at),
            iface: or(i.iface, d.iface),
            port: d.port,
            prepare: some(i.prepare),
            flags: String::new(),
            autostart: some(i.autostart),
            files: i.files,
            sound: i.sound,
        }
    }
}

impl Default for Plan {
    fn default() -> Plan {
        Plan {
            dir: "/data/modemist".into(),
            at: "/dev/smd8".into(),
            iface: "bridge0".into(),
            port: 7280,
            prepare: None,
            flags: String::new(),
            autostart: None,
            files: vec![],
            sound: None,
        }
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
    /// Kit files the profile lists that this app does not carry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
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
IFACE="${{IFACE:-{iface}}}"
PORT=${{PORT:-{port}}}
echo $$ > run.pid
{prepare}
EXTRA_FLAGS=
{sound}
while true; do
  IP=
  for i in $IFACE; do
    IP=$(ip -4 addr show "$i" 2>/dev/null | sed -n 's/.*inet \([0-9.]*\).*/\1/p' | head -n 1)
    [ -n "$IP" ] && break
  done
  if [ -n "$IP" ]; then
    ./modemist-cap --at "$AT" --listen "$IP:$PORT" --data "$PWD" {flags}$EXTRA_FLAGS >> log.txt 2>&1
    [ "$(wc -c < log.txt)" -gt 131072 ] && tail -c 65536 log.txt > log.old && mv log.old log.txt
  fi
  sleep 5
done
"#,
        at = p.at,
        iface = p.iface,
        port = p.port,
        prepare = p.prepare.as_deref().unwrap_or(":"),
        sound = sound_script(p),
        flags = if p.flags.is_empty() { String::new() } else { format!("{} ", p.flags) },
    )
}

/// `modemist.env`, which the start script reads first: the values quoted,
/// so that a list of interfaces stays one value.
pub fn settings(p: &Plan) -> String {
    format!("AT={}\nIFACE={}\nPORT={}\n", sh_quote(&p.at), sh_quote(&p.iface), p.port)
}

/// Single-quotes a word for sh.
fn sh_quote(w: &str) -> String {
    format!("'{}'", w.replace('\'', "'\\''"))
}

/// The start script's call-sound part (`install.sound`): prepare, then keep
/// the helper running and give the capability its stream; nothing when the
/// profile has no sound or the preparation fails (no sound then, the rest
/// works).
///
/// The loop ends with the start script (`kill -0 $$`: in a subshell `$$` is
/// still the script's), so a script that was stopped leaves no loop behind.
/// A helper that exits at once (port taken, options it does not know) is
/// started again after 2, 4, … up to 60 s, not every 2 s for hours; the log
/// is cut back only once it is past 64 KB (each rewrite wears the flash).
pub fn sound_script(p: &Plan) -> String {
    let Some(snd) = &p.sound else { return ":".into() };
    let d = |x: &str| x.replace("{dir}", &p.dir);
    let helper: Vec<String> = snd.helper.iter().map(|w| sh_quote(&d(w))).collect();
    let prepare = if snd.prepare.is_empty() { "true".to_string() } else { d(&snd.prepare) };
    format!(
        r#"# call sound (install.sound)
if ( {prepare} ) >> sound.log 2>&1; then
  (W=1; while kill -0 $$ 2>/dev/null; do
    T=$(date +%s)
    {helper} >> sound.log 2>&1
    [ "$(wc -c < sound.log)" -gt 65536 ] && tail -c 32768 sound.log > sound.old && mv sound.old sound.log
    if [ $(($(date +%s) - T)) -lt 10 ]; then W=$((W * 2)); [ $W -gt 60 ] && W=60; else W=1; fi
    sleep $W
  done) &
  EXTRA_FLAGS="--sound-stream {stream}"
else
  echo "call sound not prepared (see sound.log)" >> log.txt
fi"#,
        helper = helper.join(" "),
        stream = snd.stream,
    )
}

/// An init.d-style script that starts `run.sh` at boot. The install puts it
/// next to the program; a profile's `autostart` hooks it into the firmware's
/// boot (e.g. copies it to /etc/init.d). It does nothing when the program is
/// gone or `<dir>/disabled` exists, so the capability can be turned off from
/// the writable directory alone.
pub fn boot_script(p: &Plan) -> String {
    format!(
        r#"#!/bin/sh
# Modemist capability: starts it at boot. Installed by the Modemist app.
# Turn it off without touching this file: touch {d}/disabled (or delete {d}).
D={d}
case "$1" in
  start)
    [ -x "$D/run.sh" ] && [ -x "$D/modemist-cap" ] && [ ! -e "$D/disabled" ] || exit 0
    cd "$D" || exit 0
    S=; command -v setsid >/dev/null && S=setsid
    $S sh ./run.sh </dev/null >/dev/null 2>&1 &
    ;;
  stop)
    {stop}
    ;;
esac
exit 0
"#,
        d = p.dir,
        stop = stop_command(p),
    )
}

/// Stops the start script, its sound loop, the capability and the sound
/// helper, including copies an earlier install or the boot left behind: every
/// shell running `run.sh` from the install directory (a loop whose start
/// script was replaced is one: seen on a real QDC507, 2026-12-04, two such
/// loops, one restarting a helper with outdated options every 2 s for ten
/// hours), then the programs by name. Other processes started from there
/// are left alone: the QDC507's sound preparation keeps a vendor helper
/// (alsaucm_test) running for the whole boot. The shell running this is
/// spared.
pub fn stop_command(p: &Plan) -> String {
    let d = &p.dir;
    format!(
        "[ -f {d}/run.pid ] && {{ kill -- -$(cat {d}/run.pid) 2>/dev/null; kill $(cat {d}/run.pid) 2>/dev/null; }}; \
         for p in /proc/[0-9]*; do case \"$(readlink $p/cwd 2>/dev/null)\" in {d}|{d}/*) [ \"${{p#/proc/}}\" != \"$$\" ] && grep -q run.sh $p/cmdline 2>/dev/null && kill \"${{p#/proc/}}\" 2>/dev/null;; esac; done; \
         sleep 1; killall {programs} 2>/dev/null; true",
        programs = programs(p)
    )
}

/// The program names the start script runs (for killall): the capability
/// and the sound helper, if any.
fn programs(p: &Plan) -> String {
    let mut v = vec!["modemist-cap".to_string()];
    if let Some(h) = p.sound.as_ref().and_then(|s| s.helper.first()) {
        v.push(h.rsplit('/').next().unwrap_or(h).to_string());
    }
    v.join(" ")
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// The shell command for a profile's `autostart` (`{dir}` = install
/// directory); prints a marker only when the commands all succeeded, since
/// an ADB shell does not report exit codes.
pub fn autostart_command(p: &Plan, cmd: &str) -> String {
    format!("({}) && echo {AUTOSTART_OK}", cmd.replace("{dir}", &p.dir))
}

const AUTOSTART_OK: &str = "modemist-autostart-ok";

fn text(b: Vec<u8>) -> String {
    String::from_utf8_lossy(&b).trim().to_string()
}

/// Installs and starts the capability over an ADB connection.
pub async fn install<S: AsyncRead + AsyncWrite + Unpin>(
    adb: &mut Adb<S>,
    plan: &Plan,
    binary: &[u8],
    secret: &str,
    kit: Option<&std::path::Path>,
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
    let env = settings(plan);
    adb.push(env.as_bytes(), &format!("{d}/modemist.env"), 0o644, now).await.map_err(|x| e("settings", x))?;
    // The profile's files from the app's module kit (e.g. what the call
    // sound needs). A file this build of the app lacks is skipped: the rest
    // works, and the start script finds the sound unprepared.
    for f in &plan.files {
        let Some(data) = kit.map(|k| k.join(&f.kit)).and_then(|p| std::fs::read(p).ok()) else {
            rep.steps.push(format!("skipped {}: this app has no {:?} in its module kit", f.to, f.kit));
            rep.missing.push(f.kit.clone());
            continue;
        };
        if !f.sha256.is_empty() && !sha256_hex(&data).eq_ignore_ascii_case(&f.sha256) {
            return Err(format!("{}: the app's copy does not match the profile's sha256; nothing of it was copied", f.kit));
        }
        let mode = if f.mode.is_empty() { 0o644 } else { u32::from_str_radix(&f.mode, 8).unwrap_or(0o644) };
        let to = format!("{d}/{}", f.to);
        if let Some((dir, _)) = to.rsplit_once('/') {
            adb.shell(&format!("mkdir -p {dir}")).await.map_err(|x| e("mkdir", x))?;
        }
        adb.push(&data, &format!("{to}.new"), mode, now).await.map_err(|x| e(&f.to, x))?;
        adb.shell(&format!("mv -f {to}.new {to} && chmod {mode:o} {to}")).await.map_err(|x| e(&f.to, x))?;
        rep.steps.push(format!("copied {} ({} KB)", f.to, data.len() / 1024));
    }
    adb.push(run_script(plan).as_bytes(), &format!("{d}/run.sh"), 0o755, now).await.map_err(|x| e("start script", x))?;
    adb.push(boot_script(plan).as_bytes(), &format!("{d}/modemist.init"), 0o755, now).await.map_err(|x| e("boot script", x))?;
    // Some adbd builds ignore the mode sent with the file: set it again.
    adb.shell(&format!(
        "chmod 700 {d}; chmod 755 {d}/modemist-cap {d}/run.sh {d}/modemist.init; chmod 600 {d}/secret; chmod 644 {d}/modemist.env"
    ))
    .await
    .map_err(|x| e("file modes", x))?;
    rep.steps.push("wrote the pairing secret and the start script".into());
    // Stop older copies (scripts, loops, programs), then start.
    adb.shell(&stop_command(plan)).await.map_err(|x| e("stop the old copy", x))?;
    // A session of its own: adbd ends the shell's process group when the
    // command returns, which would take a plain background job with it
    // (nohup first, so the hang-up cannot land before setsid; and the
    // shell waits a second so setsid has run when it returns).
    adb.shell(&format!(
        "cd {d} && S=; command -v setsid >/dev/null && S=setsid; nohup $S sh ./run.sh >/dev/null 2>&1 </dev/null & sleep 1"
    ))
    .await
    .map_err(|x| e("start", x))?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let ps = text(adb.shell("ps 2>/dev/null || ps -ef").await.map_err(|x| e("ps", x))?);
    rep.started = ps.contains("run.sh") || ps.contains("modemist-cap");
    rep.steps.push(if rep.started { "started".into() } else { "start command sent (not seen in ps yet)".into() });
    if let Some(cmd) = &plan.autostart {
        let out = text(adb.shell(&autostart_command(plan, cmd)).await.map_err(|x| e("start at boot", x))?);
        rep.autostart = out.contains(AUTOSTART_OK);
        rep.steps.push(if rep.autostart {
            "set to start at boot".into()
        } else {
            format!("could not set it to start at boot (running now; after the module restarts, install again): {}", out.replace(AUTOSTART_OK, "").trim())
        });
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

const PROBE_MARK: &str = "modemist-inside";

/// Shell command for [`crate::hub::default_inside_probe`]: prints a mark and
/// the pairing secret when the capability in `dir` is there and switched on
/// (the same conditions the boot script checks).
pub fn probe_command(dir: &str) -> String {
    format!("[ -x {dir}/modemist-cap ] && [ -x {dir}/run.sh ] && [ ! -e {dir}/disabled ] && echo {PROBE_MARK} && cat {dir}/secret 2>/dev/null; true")
}

/// The answer to [`probe_command`]: `Some(secret)` when installed and on.
pub fn parse_probe(out: &str) -> Option<String> {
    let mut lines = out.lines().map(str::trim);
    lines.by_ref().find(|l| *l == PROBE_MARK)?;
    let secret = lines.next().unwrap_or("").to_string();
    Some(if secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()) { secret } else { String::new() })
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
        let rep = install(&mut adb, &Plan::default(), &bin, &secret, None).await.unwrap();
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
        assert!(g.shell.iter().any(|c| c.contains("nohup $S sh ./run.sh") && c.contains("setsid")));
        assert!(g.shell.iter().any(|c| c.contains("chmod 600 /data/modemist/secret")));
    }

    #[tokio::test]
    async fn sets_up_starting_at_boot() {
        for (answer, ok) in [("modemist-autostart-ok\n", true), ("mount: permission denied\n", false)] {
            let st = mock::Shared::default();
            st.lock().unwrap().answers =
                vec![("uname -m".into(), "armv7l\n".into()), ("ps".into(), "sh ./run.sh\n".into()), ("(".into(), answer.into())];
            let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
            let plan = Plan { autostart: Some("cp {dir}/modemist.init /etc/init.d/x".into()), ..Default::default() };
            let rep = install(&mut adb, &plan, b"bin", "s", None).await.unwrap();
            assert_eq!(rep.autostart, ok);
            let g = st.lock().unwrap();
            let init = String::from_utf8(g.files["/data/modemist/modemist.init"].0.clone()).unwrap();
            assert!(init.contains("D=/data/modemist") && init.contains("/disabled"), "{init}");
            assert!(g.shell.iter().any(|c| c == "(cp /data/modemist/modemist.init /etc/init.d/x) && echo modemist-autostart-ok"));
            if !ok {
                assert!(rep.steps.last().unwrap().contains("permission denied"));
            }
        }
    }

    #[tokio::test]
    async fn refuses_other_architectures() {
        let st = mock::Shared::default();
        st.lock().unwrap().answers = vec![("uname -m".into(), "mips\n".into())];
        let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
        let err = install(&mut adb, &Plan::default(), b"x", "s", None).await.unwrap_err();
        assert!(err.contains("mips"));
        assert!(st.lock().unwrap().files.is_empty(), "nothing copied");
    }

    #[test]
    fn plan_from_the_qdc507_profile() {
        let reg = modemist_profile::Registry::builtin().unwrap();
        let p = reg.match_model("QDC507").unwrap();
        let plan = Plan::from_profile(p.install.clone().expect("install section"));
        assert_eq!(plan.at, "/dev/smd9");
        assert_eq!(plan.dir, "/data/modemist");
        assert!(plan.prepare.as_deref().unwrap().contains("quectel-uart-ddp"));
        let cmd = autostart_command(&plan, plan.autostart.as_deref().expect("autostart"));
        assert!(cmd.contains("cp -f /data/modemist/modemist.init /etc/init.d/modemist"), "{cmd}");
        assert!(cmd.contains("/etc/rc5.d/S99modemist") && cmd.ends_with("&& echo modemist-autostart-ok"), "{cmd}");
        assert!(reg.match_model("RM520N-GL").unwrap().install.is_none(), "not checked on a real RM520N yet");
        // the call sound: its files from the kit, prepared before the
        // capability, which gets the stream; all of it from the profile
        assert_eq!(plan.files.len(), 4);
        assert!(plan.files.iter().any(|f| f.kit == "qdc507/qdc507_voice.ko" && f.sha256.len() == 64));
        let script = run_script(&plan);
        assert!(script.contains("sh /data/modemist/voice/prepare.sh /data/modemist/voice"), "{script}");
        assert!(script.contains("'--route-mixer' 'AFE_PCM_RX_Voice Mixer VoLTE=1:0'"), "{script}");
        assert!(script.contains("EXTRA_FLAGS=\n") && script.contains("$EXTRA_FLAGS >> log.txt"), "{script}");
        assert!(boot_script(&plan).contains("kill -- -$(cat"), "stops run.sh's whole group (helpers too)");
        assert!(boot_script(&plan).contains("killall modemist-cap modemist-voice"));
    }

    /// FM650 (tried on a real FM650-CN, 2026-12-11): AT through the vendor's
    /// atrouter on TCP, the writable /mnt/data, the NCM interface, and the
    /// boot script in /etc; connmand's keep timeout set at every start;
    /// no call sound inside.
    #[test]
    fn plan_from_the_fm650_profile() {
        let reg = modemist_profile::Registry::builtin().unwrap();
        let p = reg.match_model("FM650-CN").unwrap();
        let plan = Plan::from_profile(p.install.clone().expect("install section"));
        assert_eq!(plan.at, "tcp://127.0.0.1:50000");
        assert_eq!(plan.dir, "/mnt/data/modemist");
        // NCM puts the address on sipa_usb0, ECM on the bridge tether
        assert_eq!(plan.iface, "sipa_usb0 tether");
        assert!(plan.files.is_empty() && plan.sound.is_none());
        let script = run_script(&plan);
        assert!(script.contains("AT=${AT:-tcp://127.0.0.1:50000}") && script.contains("IFACE=\"${IFACE:-sipa_usb0 tether}\""), "{script}");
        assert_eq!(settings(&plan), "AT='tcp://127.0.0.1:50000'\nIFACE='sipa_usb0 tether'\nPORT=7280\n");
        // connmand waits 15 s before ending the data connection on a lost attach
        let keep = "[ \"$(getprop persist.keep.timeout)\" = 15 ] || setprop persist.keep.timeout 15 >/dev/null 2>&1\n";
        assert!(script.contains(&format!("echo $$ > run.pid\n{keep}")), "{script}");
        let cmd = autostart_command(&plan, plan.autostart.as_deref().expect("autostart"));
        assert!(cmd.contains("cp -f /mnt/data/modemist/modemist.init /etc/init.d/modemist"), "{cmd}");
        assert!(cmd.contains("mount -o remount,ro /") && cmd.ends_with("&& echo modemist-autostart-ok"), "{cmd}");
        assert!(boot_script(&plan).contains("D=/mnt/data/modemist"));
    }

    #[tokio::test]
    async fn copies_the_profiles_kit_files() {
        let kit = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(kit.path().join("m")).unwrap();
        std::fs::write(kit.path().join("m/helper"), b"helper").unwrap();
        std::fs::write(kit.path().join("m/blob"), b"blob").unwrap();
        let file = |kit: &str, to: &str, mode: &str, sha: &str| modemist_profile::InstallFile {
            kit: kit.into(),
            to: to.into(),
            mode: mode.into(),
            sha256: sha.into(),
        };
        let plan = Plan {
            files: vec![
                file("m/helper", "voice/helper", "755", ""),
                file("m/blob", "voice/blob", "", &sha256_hex(b"blob")),
                file("m/absent", "voice/absent", "", ""),
            ],
            ..Plan::default()
        };
        let st = mock::Shared::default();
        st.lock().unwrap().answers = vec![("uname -m".into(), "armv7l\n".into()), ("ps".into(), "sh ./run.sh\n".into())];
        let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
        let rep = install(&mut adb, &plan, b"bin", "s", Some(kit.path())).await.unwrap();
        assert_eq!(rep.missing, vec!["m/absent".to_string()], "a file this app lacks is skipped, not fatal");
        {
            let g = st.lock().unwrap();
            assert_eq!(g.files["/data/modemist/voice/helper.new"], (b"helper".to_vec(), 0o755));
            assert_eq!(g.files["/data/modemist/voice/blob.new"].1, 0o644);
            assert!(g.shell.iter().any(|c| c == "mv -f /data/modemist/voice/helper.new /data/modemist/voice/helper && chmod 755 /data/modemist/voice/helper"));
        }
        // A kit file that is not the one the profile pinned is refused.
        let bad = Plan { files: vec![file("m/blob", "voice/blob", "", &"0".repeat(64))], ..Plan::default() };
        let st = mock::Shared::default();
        st.lock().unwrap().answers = vec![("uname -m".into(), "armv7l\n".into())];
        let mut adb = Adb::connect(mock::device(st.clone()), Duration::from_secs(2)).await.unwrap();
        let err = install(&mut adb, &bad, b"bin", "s", Some(kit.path())).await.unwrap_err();
        assert!(err.contains("sha256"), "{err}");
        assert!(!st.lock().unwrap().files.contains_key("/data/modemist/voice/blob.new"));
    }

    #[test]
    fn the_sound_part_of_the_start_script() {
        assert_eq!(sound_script(&Plan::default()), ":", "no sound section: nothing");
        let plan = Plan {
            sound: Some(modemist_profile::Sound {
                prepare: "sh {dir}/voice/prepare.sh {dir}/voice".into(),
                helper: vec!["{dir}/voice/helper".into(), "--mixer".into(), "A B=1:0".into(), "it's".into()],
                stream: "tcp://127.0.0.1:7290".into(),
            }),
            ..Plan::default()
        };
        let s = sound_script(&plan);
        assert!(s.contains("if ( sh /data/modemist/voice/prepare.sh /data/modemist/voice ) >> sound.log"), "{s}");
        assert!(s.contains("'/data/modemist/voice/helper' '--mixer' 'A B=1:0' 'it'\\''s'"), "{s}");
        assert!(s.contains("EXTRA_FLAGS=\"--sound-stream tcp://127.0.0.1:7290\""), "{s}");
        assert!(s.contains("while kill -0 $$ 2>/dev/null; do"), "the loop ends with the script: {s}");
        assert!(s.contains("W=$((W * 2)); [ $W -gt 60 ] && W=60"), "quick exits back off: {s}");
        assert!(run_script(&plan).contains(&s));
        assert_eq!(programs(&plan), "modemist-cap helper");
        let stop = stop_command(&plan);
        assert!(stop.contains(r#"case "$(readlink $p/cwd 2>/dev/null)" in /data/modemist|/data/modemist/*)"#), "{stop}");
        assert!(stop.contains(r#"[ "${p#/proc/}" != "$$" ] && grep -q run.sh $p/cmdline 2>/dev/null && kill"#), "{stop}");
        assert!(stop.ends_with("sleep 1; killall modemist-cap helper 2>/dev/null; true"), "{stop}");
        assert!(boot_script(&plan).contains(&stop));
    }

    /// The start script, after reading `modemist.env`, takes the address of
    /// the first listed interface that has one (FM650 2026-12-13: switched
    /// to ECM, the address was on tether, and the capability, waiting for
    /// sipa_usb0, never started).
    #[cfg(unix)]
    #[test]
    fn finds_the_address_on_the_first_listed_interface_that_has_one() {
        use std::os::unix::fs::PermissionsExt;
        let plan = Plan { iface: "sipa_usb0 tether".into(), ..Plan::default() };
        let script = run_script(&plan);
        let start = script.find("  IP=\n").expect("the search");
        let end = start + script[start..].find("  done\n").unwrap() + "  done\n".len();
        let head = script.lines().filter(|l| l.starts_with("IFACE=")).collect::<Vec<_>>().join("\n");
        let bin = tempfile::tempdir().unwrap();
        let ip = bin.path().join("ip");
        // `ip -4 addr show IF`: tether always has an address, sipa_usb0 only with NCM=1
        std::fs::write(
            &ip,
            "#!/bin/sh\ncase \"$4\" in\n  sipa_usb0) [ -n \"$NCM\" ] && echo '    inet 192.168.225.1/24 scope global sipa_usb0';;\n  \
             tether) echo '    inet 192.168.225.9/24 brd 192.168.225.255 scope global tether';;\nesac\ntrue\n",
        )
        .unwrap();
        std::fs::set_permissions(&ip, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default());
        for (ncm, env, want) in [
            ("", settings(&plan), "192.168.225.9"),
            ("1", settings(&plan), "192.168.225.1"),
            ("", String::new(), "192.168.225.9"), // no modemist.env: the script's own default
            ("", settings(&Plan { iface: "sipa_usb0".into(), ..Plan::default() }), ""),
        ] {
            let sh = format!("{env}{head}\n{}echo \"[$IP]\"\n", &script[start..end]);
            let out = std::process::Command::new("sh").arg("-c").arg(&sh).env("PATH", &path).env("NCM", ncm).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("[{want}]"), "{sh}\n{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    /// The generated scripts parse (`sh -n`), with and without call sound.
    #[test]
    fn scripts_parse() {
        let with_sound = Plan {
            prepare: Some("for i in 1 2; do true; done; true".into()),
            sound: Some(modemist_profile::Sound {
                prepare: "sh {dir}/voice/prepare.sh {dir}/voice".into(),
                helper: vec!["{dir}/voice/helper".into(), "--route-mixer".into(), "A B=1:0".into()],
                stream: "tcp://127.0.0.1:7290".into(),
            }),
            ..Plan::default()
        };
        for plan in [Plan::default(), with_sound] {
            for (what, script) in [("run.sh", run_script(&plan)), ("boot", boot_script(&plan)), ("stop", stop_command(&plan))] {
                let out = std::process::Command::new("sh")
                    .arg("-n")
                    .stdin(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .and_then(|mut c| {
                        use std::io::Write;
                        c.stdin.take().unwrap().write_all(script.as_bytes())?;
                        c.wait_with_output()
                    })
                    .unwrap();
                assert!(out.status.success(), "{what}: {}\n{script}", String::from_utf8_lossy(&out.stderr));
            }
        }
    }

    #[test]
    fn probe_answers() {
        let s = "ab".repeat(32);
        assert_eq!(parse_probe(&format!("modemist-inside\n{s}\n")), Some(s.clone()));
        assert_eq!(parse_probe("modemist-inside\n"), Some(String::new()), "secret unreadable");
        assert_eq!(parse_probe("modemist-inside\ncat: can't open\n"), Some(String::new()));
        assert_eq!(parse_probe(""), None, "not installed or switched off");
        assert_eq!(parse_probe("/bin/sh: [: not found\n"), None);
        let cmd = probe_command("/data/modemist");
        assert!(cmd.contains("[ ! -e /data/modemist/disabled ]") && cmd.contains("cat /data/modemist/secret"), "{cmd}");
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
