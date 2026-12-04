# Modemist

Tools for USB cellular modules (4G / 5G): status, SMS, calls and module
settings from a web page — on a Mac, Windows or Android computer through
the app, or straight from an iPad when the module runs Modemist itself.

> **Status: Rust rewrite (2026-12-03).** Tested with fake modules (unit,
> integration and black-box tests) and on one real module, a DJI QDC507
> (Quectel EC25 class): the app reads it over USB on a Mac, and
> `modemist-cap` ran inside it (AT on /dev/smd9, HTTPS, pairing; 3.5 MB of
> memory). The earlier Go version is in [`legacy/`](legacy/README.md).

[中文说明在下面](#中文说明)

## How it is put together

Two parts ([`docs/cap-api-v1.md`](docs/cap-api-v1.md)):

- **The capability** (`crates/cap`) manages one module over its AT port:
  status, SMS with an archive, calls and their sound (WebRTC), module
  settings. It serves an HTTP API and the page. The same code runs **inside
  a module** (`modemist-cap`, a 4.8 MB static ARMv7 program) or **inside the
  app** as a library, one instance per module.
- **The app** (`crates/host` + `app/`, Tauri) finds modules on the computer,
  runs the setup wizard, installs the capability into modules that allow it,
  and routes the page to each module's capability: the one inside the
  module if there is one, its own otherwise.

| Crate | What |
|---|---|
| `crates/at` | AT sessions over a byte stream, risky-command list, opening serial ports / pseudo-terminals / TCP |
| `crates/baseline` | standard 27.007 / 27.005 parsers |
| `crates/sms` | SMS PDU codec (GSM 7-bit, UCS-2, long messages) |
| `crates/profile` | module profiles (`profiles/*.yaml`, built in at compile time) |
| `crates/store` | archive of messages and calls (redb) |
| `crates/media` | call sound: WebRTC answerer (str0m, G.711), sound streams |
| `crates/certs` | the module's own certificates for HTTPS |
| `crates/http` | local-only request checks, HTTP + HTTPS on one port |
| `crates/cap` | the capability (library + `modemist-cap`) |
| `crates/host` | the app's logic: USB scanning, hub, routing, setup wizard, installing (+ `modemist serve`) |
| `crates/adb` | a small ADB client (shell, push) |
| `crates/fakemodem` | a fake module (+ `modemist-fake`) for development and tests |
| `app/` | the Tauri app (macOS, Windows, Android) |
| `tests/blackbox` | the API v1 tests, run against any implementation |
| `web/` | the page (the app and the capability serve the same one) |
| `module/` | what runs inside modules besides the capability: `voice/` (generic call-sound helper), `qdc507/` (DJI QDC507 only); `make-kit.sh` builds the app's module kit |
| `third_party/` | what comes from others: MaVo's two QDC507 kernel modules (GPL-2.0, binaries), license texts, the Rust crate list — see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) |

## Build and test

Rust (stable) with `rustup`; for the module build also `zig` and
`cargo install cargo-zigbuild`; macOS needs nothing else (USB through nusb).

```bash
cargo test --workspace --exclude modemist-app
cargo build -p modemist-cap -p modemist-fakemodem   # the black-box tests use both
cargo test -p modemist-blackbox                      # MODEMIST_IMPL=go tests legacy/ instead
```

```bash
cargo run -p modemist-host --bin modemist -- serve --fake 3   # http://127.0.0.1:7280/
```

```bash
cargo zigbuild --target armv7-unknown-linux-musleabihf --profile module -p modemist-cap
```

The app: copy the module build to `app/resources/modemist-cap-armv7` (to
offer installing into modules), run `module/make-kit.sh` (the module kit,
with the third-party notices and licenses), then `cd app && cargo tauri build`.
`MODEMIST_FAKE=2` starts it with two fake modules. Android:
`cargo tauri android build --target aarch64 --apk` (`--features fake` for
fake modules).

Windows from a Mac (2026-12-04): `rustup target add x86_64-pc-windows-gnu`
(MinGW: `brew install mingw-w64`), then
`cargo tauri build --target x86_64-pc-windows-gnu --bundles nsis`. Homebrew's
makensis 3.13 crashes (`std::bad_alloc` in NSIS's own StrFunc.nsh) on this
macOS; Debian's makensis builds the same script:
`docker run --rm -v $PWD:$PWD -v ~/Library/Caches/tauri:$HOME/Library/Caches/tauri -w $PWD/target/x86_64-pc-windows-gnu/release/nsis/x64 debian:stable-slim sh -c 'apt-get update && apt-get install -y nsis && makensis installer.nsi'`
(writes `nsis-output.exe`). The macOS `.dmg` step times out when Finder
cannot be scripted; `hdiutil create -volname Modemist -srcfolder <dir with
Modemist.app and an Applications link> -format UDZO …` makes it. App icons:
`app/icons/src/build.sh` (draws them, then `cargo tauri icon`).

## Not done / not checked

- Only the DJI QDC507 has been tried; Windows (COM ports) is not ported yet;
  Android USB with a real module is untested.
- Installing into a module follows the module profile's `install:` section
  (AT device inside, what to stop first, how to start at boot); only the
  QDC507 has one. On the QDC507 starting at boot adds two files to its
  read-only root filesystem (`/etc/init.d/modemist`, `/etc/rc5.d/S99modemist`;
  no firmware file is changed; `touch /data/modemist/disabled` turns it
  off). After a restart the capability serves about 100 s after power-on:
  it waits for the kernel's random pool (TLS). A module in QMI mode gives
  the computer no network interface, so the app cannot reach a capability
  inside it: that needs ECM / NCM. On the QDC507 in ECM mode it all
  worked on a Mac (network interface with an address, data through the
  module, the app finding the capability inside the module and passing
  requests on). macOS does not bring up a USB network interface that
  appears while the screen is locked; after unlocking, the module has to
  re-enumerate (replug or restart).
- Call sound from inside the module works on the QDC507 (2026-12-04: a call
  answered in a Mac browser, heard both ways, consecutive calls fine): the
  profile's `install.files` / `install.sound` copy and start `module/voice`
  `modemist-voice` with the QDC507's settings; the module needs MaVo's two
  kernel modules (GPL-2.0, kept unchanged in `third_party/mavo/`; see
  [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)). A long call is not
  tried yet. A module's USB sound card read on the computer (call sound for
  modules without a capability inside, `crates/soundcard`): macOS (CoreAudio,
  tried on the QDC507's card), Windows (WASAPI) and Android (AAudio, the app
  lists the devices in Kotlin) are written; Windows and Android are only
  compiled, not tried with a real card; Linux has none.
- Inside a module, new messages and rings reach the capability only if the
  module sends unsolicited lines to its AT channel: the profile's
  `install.urc_port` (QDC507: `all`); a 30 s storage check backs it up.

## License

Not chosen yet. Until a license file is added, all rights are reserved.

Parts from others keep their own licenses: see
[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md). Among them, MaVo's two
kernel modules for the QDC507 are included as binaries under GPL-2.0.

---

## 中文说明

Modemist：给 USB 蜂窝模块（4G / 5G）用的工具。用网页看状态、收发短信、打电话、改模块设置。电脑和安卓经 app 用；模块里能跑程序的，iPad 直接连模块用。

**结构**：两块。**能力程序**（`crates/cap`）管一块模块，对外给 HTTP 接口和网页，一份代码两种跑法：模块里单独跑（`modemist-cap`，ARMv7 静态 4.8 MB），或者当库带在 app 里（一块模块一个实例）。**app**（`crates/host` + `app/`，Tauri）找模块、跑设置向导、往允许的模块里装能力程序，并把网页分到每块模块的能力程序：模块里有就连模块里的，没有就用自己的。接口见 `docs/cap-api-v1.md`。

**现状（2026-12-03）**：Rust 版在假模块上测过（单元、集成、黑盒测试都过），也在一块真模块大疆 QDC507 上试过：Mac 上经 USB 读状态、短信、档案功能都对；`modemist-cap` 在模块里跑通（AT 走 /dev/smd9、HTTPS、配对，内存 3.5 MB）。Windows（COM 口）还没移植；电脑端读写模块 USB 声卡（`crates/soundcard`）：Mac（CoreAudio，在 QDC507 的声卡上试过）、Windows（WASAPI）、安卓（AAudio，设备由 Kotlin 列出）都写了，Windows 和安卓只编译过、没接真声卡试，Linux 没有；装进模块按档案里的 `install:` 段走，目前只有 QDC507 有（含开机自启、通话声音：2026-12-04 在 Mac 浏览器上接听，两边都听得清；要 MaVo 的两个内核模块，GPL-2.0，原样放在 `third_party/mavo/`）；模块在 QMI 模式下电脑上没有网卡，连不到模块里的能力程序，向导会建议切 ECM，切完 app 自动连过去。旧的 Go 版在 `legacy/`。

许可还没定；加许可文件之前，保留所有权利。第三方部分各按自己的许可，见 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)（其中 MaVo 的两个 QDC507 内核模块以 GPL-2.0 二进制随附）。
