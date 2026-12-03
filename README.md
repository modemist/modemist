# Modemist

Tools for USB cellular modules (4G / 5G): status, SMS, calls and module
settings from a web page — on a Mac, Windows or Android computer through
the app, or straight from an iPad when the module runs Modemist itself.

> **Status: Rust rewrite (2026-12-03).** Everything below is tested with
> fake modules (unit, integration and black-box tests); nothing of the Rust
> version has run on a real module yet. The earlier Go version is in
> [`legacy/`](legacy/README.md) (it was checked on a DJI QDC507).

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
| `web/` | the page (for now the developer page) |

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
offer installing into modules), then `cd app && cargo tauri build`.
`MODEMIST_FAKE=2` starts it with two fake modules. Android:
`cargo tauri android build --target aarch64 --apk` (`--features fake` for
fake modules).

## Not done / not checked

- Nothing of the Rust version has run on a real module; Windows (COM ports)
  is not ported yet; Android USB with a real module is untested.
- Installing into a module: the AT device inside the module, its network
  interface and starting at boot depend on the firmware and have to be
  found on a real module (`crates/host/src/install.rs`, `Plan`).
- The host's USB sound card (call sound for modules without a capability
  inside) is not ported yet.
- The page is still the developer page; the real UI comes later.

## License

Not chosen yet. Until a license file is added, all rights are reserved.

---

## 中文说明

Modemist：给 USB 蜂窝模块（4G / 5G）用的工具。用网页看状态、收发短信、打电话、改模块设置。电脑和安卓经 app 用；模块里能跑程序的，iPad 直接连模块用。

**结构**：两块。**能力程序**（`crates/cap`）管一块模块，对外给 HTTP 接口和网页，一份代码两种跑法：模块里单独跑（`modemist-cap`，ARMv7 静态 4.8 MB），或者当库带在 app 里（一块模块一个实例）。**app**（`crates/host` + `app/`，Tauri）找模块、跑设置向导、往允许的模块里装能力程序，并把网页分到每块模块的能力程序：模块里有就连模块里的，没有就用自己的。接口见 `docs/cap-api-v1.md`。

**现状（2026-12-03）**：Rust 版全部只在假模块上测过（单元、集成、黑盒测试都过）；还没上真模块。Windows（COM 口）、电脑端读写模块 USB 声卡还没移植；装进模块时模块里的 AT 设备、网卡名、开机自启要在真模块上摸清。旧的 Go 版在 `legacy/`。

许可还没定；加许可文件之前，保留所有权利。
