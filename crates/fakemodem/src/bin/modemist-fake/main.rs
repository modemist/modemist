//! modemist-fake pretends to be a module's AT port on a pseudo-terminal, so
//! the tools can be developed and tested without hardware:
//!
//! ```text
//! modemist-fake                  # prints e.g. /dev/ttys012
//! modemist term --tty /dev/ttys012
//! ```
//!
//! Answers imitate a Quectel RM520N-GL; values are made up. Type `urc`,
//! `ring`, `sms` (a long Chinese message) or `sms-en` plus Enter in its
//! window to play the network side.
//!
//! Flags:
//!
//! - `--control ADDR`: serve the test control API on this address (e.g.
//!   127.0.0.1:0), see control.rs;
//! - `--fresh`: start as a module fresh from the shop (QMI, IMS and auto
//!   dial off);
//! - `--json`: print `{"tty": "...", "control": "..."}` as one JSON line
//!   instead of the bare path.

#[cfg(unix)]
mod control;
#[cfg(unix)]
mod pty;

use std::process::ExitCode;

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!("modemist-fake: pseudo-terminals need a Unix system");
    ExitCode::FAILURE
}

#[cfg(unix)]
struct Args {
    control: Option<String>,
    tcp: Option<String>,
    fresh: bool,
    json: bool,
}

#[cfg(unix)]
const USAGE: &str = "usage: modemist-fake [--control ADDR] [--tcp ADDR] [--fresh] [--json]
  --control ADDR  serve the test control API on this address (e.g. 127.0.0.1:0)
  --tcp ADDR      serve the AT port on TCP (one client at a time) instead of a pseudo-terminal
  --fresh         start as a module fresh from the shop (QMI, IMS and auto dial off)
  --json          print {\"tty\", \"control\"} as one JSON line instead of the bare path";

/// Parses flags the way Go's flag package does: `-x` or `--x`, values as
/// `--control ADDR` or `--control=ADDR`.
#[cfg(unix)]
fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        control: None,
        tcp: None,
        fresh: false,
        json: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        if arg == "--" {
            break;
        }
        let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            break; // first non-flag argument ends the flags
        };
        let (name, value) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (flag, None),
        };
        let boolean = |v: Option<String>| match v.as_deref() {
            None | Some("true") | Some("1") | Some("t") | Some("T") | Some("TRUE")
            | Some("True") => Ok(true),
            Some("false") | Some("0") | Some("f") | Some("F") | Some("FALSE") | Some("False") => {
                Ok(false)
            }
            Some(o) => Err(format!("invalid boolean value {o:?} for -{name}")),
        };
        match name {
            "control" => {
                a.control = Some(match value {
                    Some(v) => v,
                    None => it.next().ok_or("flag needs an argument: -control")?,
                })
            }
            "tcp" => {
                a.tcp = Some(match value {
                    Some(v) => v,
                    None => it.next().ok_or("flag needs an argument: -tcp")?,
                })
            }
            "fresh" => a.fresh = boolean(value)?,
            "json" => a.json = boolean(value)?,
            "h" | "help" => return Err(String::new()),
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }
    Ok(a)
}

#[cfg(unix)]
fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("modemist-fake: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("modemist-fake: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
async fn run(args: Args) -> std::io::Result<()> {
    use modemist_fakemodem::Modem;
    use tokio::io::{AsyncBufReadExt, BufReader};

    // --tcp: the AT port on TCP, one client at a time (a capability in a
    // container or on another machine dials it as tcp://host:port).
    let tcp = match &args.tcp {
        Some(addr) => Some(tokio::net::TcpListener::bind(addr).await?),
        None => None,
    };
    let (master, _slave, name) = match &tcp {
        Some(ln) => (None, None, format!("tcp://{}", ln.local_addr()?)),
        None => {
            // The slave stays open (in raw mode) until the program ends, so
            // the master does not see end of file between clients.
            let pty::Pty { master, slave, name } = pty::Pty::open()?;
            (Some(master), Some(slave), name)
        }
    };

    let m = if args.fresh {
        Modem::new_fresh()
    } else {
        Modem::new()
    };
    let ctl_url = match &args.control {
        Some(addr) => control::control(m.clone(), addr).await?,
        None => String::new(),
    };
    if args.json {
        println!("{}", serde_json::json!({"tty": name, "control": ctl_url}));
    } else {
        println!("{name}");
    }
    eprintln!("modemist-fake: connect with  modemist term --tty {name}");
    eprintln!(
        "modemist-fake: type urc, ring, sms (long Chinese) or sms-en + Enter here; Ctrl-C to stop"
    );

    let stdin_modem = m.clone();
    tokio::spawn(async move {
        let m = stdin_modem;
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            let r = match l.trim() {
                "urc" => {
                    m.inject(r#"+CMTI: "ME",3"#);
                    Ok(())
                }
                "ring" => {
                    m.inject("RING");
                    m.inject(r#"+CLIP: "10086",129"#);
                    Ok(())
                }
                "sms" => m.deliver_sms(
                    "10086",
                    &"尊敬的客户，您本月套餐内通用流量已使用 80%。".repeat(3),
                ),
                "sms-en" => m.deliver_sms("+8613800138000", "Your verification code is 482913."),
                _ => Ok(()),
            };
            if let Err(e) = r {
                eprintln!("modemist-fake: {e}");
            }
        }
    });
    match (tcp, master) {
        (Some(ln), _) => loop {
            let (s, _) = ln.accept().await?;
            let _ = s.set_nodelay(true);
            m.serve(s).await?;
        },
        (None, Some(master)) => m.serve(master).await,
        (None, None) => unreachable!(),
    }
}
