//! Development check of the sound cards on this computer.
//!
//!   cargo run -p modemist-soundcard --example cards
//!       lists the cards (one JSON line each)
//!   cargo run -p modemist-soundcard --example cards -- open 2c7c:0125 [SECONDS]
//!       opens the module's card by its USB ids for SECONDS (3): reads what
//!       the card captures and plays silence into it, then prints the counts
//!
//! Plays nothing audible; capturing from a card may ask for microphone
//! access (the terminal's).

use std::time::{Duration, Instant};

use modemist_media::{Endpoint, FRAME_DURATION, FRAME_SAMPLES};
use modemist_soundcard::{HostCard, cards};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        for c in cards().expect("listing the cards") {
            println!("{}", serde_json::to_string(&c).unwrap());
        }
        return;
    }
    if args[0] != "open" || args.len() < 2 {
        eprintln!("usage: cards [open VID:PID [SECONDS]]");
        std::process::exit(2);
    }
    let (v, p) = args[1].split_once(':').expect("VID:PID");
    let card = HostCard::usb(u16::from_str_radix(v, 16).unwrap(), u16::from_str_radix(p, 16).unwrap());
    let secs: f64 = args.get(2).map(|s| s.parse().unwrap()).unwrap_or(3.0);
    let d = card.find().unwrap_or_else(|e| panic!("{e}"));
    println!("input {} ({}), output {} ({})", d.input.name, d.input.id, d.output.name, d.output.id);
    let t0 = Instant::now();
    let ep = tokio::task::spawn_blocking(move || card.open_now()).await.unwrap().unwrap_or_else(|e| panic!("{e}"));
    println!("opened in {} ms", t0.elapsed().as_millis());

    let until = Instant::now() + Duration::from_secs_f64(secs);
    let (mut frames, mut nonzero, mut peak) = (0u64, 0u64, 0i32);
    let mut tick = tokio::time::interval(FRAME_DURATION);
    let silence = [0i16; FRAME_SAMPLES];
    let mut buf = [0i16; FRAME_SAMPLES];
    while Instant::now() < until {
        tokio::select! {
            r = ep.read_frame(&mut buf) => {
                if r.is_err() { println!("the card ended"); break; }
                frames += 1;
                for &s in &buf {
                    let a = (s as i32).abs();
                    if a > 0 { nonzero += 1; }
                    peak = peak.max(a);
                }
            }
            _ = tick.tick() => ep.write_frame(&silence),
        }
    }
    let took = t0.elapsed().as_secs_f64();
    ep.close();
    println!("{frames} frames read in {secs} s (want ~{:.0}); {nonzero} non-zero samples, peak {peak}", secs * 50.0);
    println!("{}", ep.summary());
    println!("closed; {took:.2} s in all");
}
