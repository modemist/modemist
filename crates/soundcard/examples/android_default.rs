//! Android development check: opens the default sound device (AAudio device
//! id 0) through the same path the app uses for a module's USB sound card,
//! for SECONDS (3), reads what it captures, plays silence, prints the counts.
//! On a phone or emulator without a USB sound card this still checks loading
//! AAudio, 8 kHz streams, the callbacks' pace and closing.
//!
//!   CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$NDK_HOME/toolchains/llvm/prebuilt/darwin-x86_64/bin/aarch64-linux-android26-clang \
//!     cargo build -p modemist-soundcard --example android_default --target aarch64-linux-android
//!   adb push target/aarch64-linux-android/debug/examples/android_default /data/local/tmp/
//!   adb shell /data/local/tmp/android_default 3

#[cfg(target_os = "android")]
#[tokio::main]
async fn main() {
    use std::time::{Duration, Instant};

    use modemist_media::{Endpoint, FRAME_DURATION, FRAME_SAMPLES};
    use modemist_soundcard::{Card, HostCard, set_lister};

    let secs: f64 = std::env::args().nth(1).map(|s| s.parse().unwrap()).unwrap_or(3.0);
    set_lister(Box::new(|| {
        Ok(vec![Card { id: "0".into(), name: "default".into(), inputs: 1, outputs: 1, ..Card::default() }])
    }));
    let card = HostCard::by_id("0");
    let t0 = Instant::now();
    let ep = match tokio::task::spawn_blocking(move || card.open_now()).await.unwrap() {
        Ok(ep) => ep,
        Err(e) => {
            println!("open failed: {e}");
            std::process::exit(1)
        }
    };
    println!("opened in {} ms", t0.elapsed().as_millis());
    let until = Instant::now() + Duration::from_secs_f64(secs);
    let (mut frames, mut nonzero) = (0u64, 0u64);
    let mut tick = tokio::time::interval(FRAME_DURATION);
    let silence = [0i16; FRAME_SAMPLES];
    let mut buf = [0i16; FRAME_SAMPLES];
    while Instant::now() < until {
        tokio::select! {
            r = ep.read_frame(&mut buf) => {
                if r.is_err() { println!("the device ended"); break; }
                frames += 1;
                nonzero += buf.iter().filter(|s| **s != 0).count() as u64;
            }
            _ = tick.tick() => ep.write_frame(&silence),
        }
    }
    ep.close();
    println!("{frames} frames read in {secs} s (want ~{:.0}); {nonzero} non-zero samples", secs * 50.0);
    println!("{}", ep.summary());
}

#[cfg(not(target_os = "android"))]
fn main() {
    eprintln!("android_default: Android only (see the comment at the top)");
}
