# Building and testing

Rust (stable) with `rustup`. For the in-module build also `zig` and
`cargo install cargo-zigbuild`. macOS needs nothing else (USB goes through
nusb).

## Tests

```bash
cargo test --workspace --exclude modemist-app
cargo build -p modemist-cap -p modemist-fakemodem   # the black-box tests use both
cargo test -p modemist-blackbox                      # MODEMIST_IMPL=go tests legacy/ instead
```

## Running without a module

```bash
cargo run -p modemist-host --bin modemist -- serve --fake 3   # http://127.0.0.1:7280/
```

## The program that runs inside a module

```bash
cargo zigbuild --target armv7-unknown-linux-musleabihf --profile module -p modemist-cap
```

## The app

1. Copy the module build to `app/resources/modemist-cap-armv7` (so the app
   can offer installing into modules).
2. Run `module/make-kit.sh` (the module kit, with the third-party notices
   and licenses).
3. `cd app && cargo tauri build`.

`MODEMIST_FAKE=2` starts the app with two fake modules.

Android: `cargo tauri android build --target aarch64 --apk` (`--features fake`
for fake modules).

App icons: `app/icons/src/build.sh` (draws them, then runs `cargo tauri icon`).

## Windows installer from a Mac

`rustup target add x86_64-pc-windows-gnu` (MinGW: `brew install mingw-w64`),
then `cargo tauri build --target x86_64-pc-windows-gnu --bundles nsis`.

Homebrew's makensis 3.13 crashes on recent macOS (`std::bad_alloc` in NSIS's
own StrFunc.nsh). Debian's makensis builds the same script:

```bash
docker run --rm -v $PWD:$PWD -v ~/Library/Caches/tauri:$HOME/Library/Caches/tauri -w $PWD/target/x86_64-pc-windows-gnu/release/nsis/x64 debian:stable-slim sh -c 'apt-get update && apt-get install -y nsis && makensis installer.nsi'
```

This writes `nsis-output.exe`.

## macOS .dmg

Tauri's `.dmg` step times out when Finder cannot be scripted. `hdiutil`
makes it instead:

```bash
hdiutil create -volname Modemist -srcfolder <dir with Modemist.app and an Applications link> -format UDZO Modemist.dmg
```
