# Modemist

Use a USB cellular module (4G / 5G) from a web page: signal and cell
status, SMS, calls and module settings. On a Mac, Windows or Android
computer it runs as an app. On a module that can run programs of its own,
Modemist can run inside the module, and then any browser — an iPad, say —
uses the module directly.

[中文说明](README.cn.md)

![A module's status in the Mac app: network, signal, serving cell, the four antennas, data connection](screen_shoot/module-overview.png)

## What it does

- **Status**: signal, serving cell, operator, registration, temperature,
  data connection.
- **SMS**: send and receive. Messages are kept in an archive per SIM and
  then removed from the module, so its storage never fills up.
- **Calls**: answer and place calls in the browser (WebRTC), hold, keypad,
  with a call log.
- **Settings**: bands, network mode, USB mode, APN, SIM slot, radio on/off
  and more, depending on the module. Risky changes ask first.
- **Setup on plug-in**: checks the module, proposes what this computer
  needs (for example the USB mode) and applies it after you confirm.
- **AT terminal**, with a list of risky commands that need confirming.
- Several modules on one computer.
- Chinese and English (Settings → General; Chinese by default). The app
  can open at login with only its menu bar / tray icon.

Any module that answers the standard 3GPP AT commands gets the basics. A
YAML profile adds what is specific to a module: see
[`profiles/README.md`](profiles/README.md).

## Screenshots

<table>
<tr>
<td width="50%"><img src="screen_shoot/sms.png" alt="SMS conversations"></td>
<td width="50%"><img src="screen_shoot/setup-wizard.png" alt="Setup wizard"></td>
</tr>
<tr>
<td align="center">SMS</td>
<td align="center">Setup wizard when a module is plugged in</td>
</tr>
<tr>
<td align="center"><img src="screen_shoot/phone-sms.png" alt="SMS on a phone" width="260"></td>
<td align="center"><img src="screen_shoot/menu-bar-panel.png" alt="Menu bar panel" width="320"></td>
</tr>
<tr>
<td align="center">On a phone</td>
<td align="center">Menu bar panel (macOS)</td>
</tr>
</table>

Taken with fake modules (`modemist serve --fake 3`), English interface.
Calls, the AT terminal, network settings, dark mode and more are in
[`screen_shoot/`](screen_shoot/).

## Status

### Modules

| Module | Chip | Profile | Tried on a real module |
|---|---|---|---|
| DJI QDC507 (Quectel EC25 class, LTE) | Qualcomm | ✅ | ✅ with a Mac: status, SMS, settings, USB mode switch, data through the module, running inside the module (starts at boot), calls heard both ways |
| Quectel RM520N-GL / RM530N-GL | Qualcomm | ✅ | not yet |
| Quectel RM500Q-GL / RM502Q | Qualcomm | ✅ | not yet |
| Quectel RM500U-CN / RM500U-CNV / RG500U / RG200U | UNISOC | ✅ | not yet |
| Fibocom FM150 / FG150 | Qualcomm | ✅ | not yet |
| Fibocom FM160 | Qualcomm | ✅ | not yet |
| Fibocom FM650 / FG650 | UNISOC | ✅ | not yet |
| Other modules | — | — | standard 3GPP commands only |

Profiles not yet tried are written from the vendors' AT manuals and checked
against the manuals' example answers (`profiles/*/*.test.yaml`). If you
have one of these modules, an issue saying what worked and what did not
helps.

### Platforms

| Where | State |
|---|---|
| macOS (Apple silicon) | App with a menu bar icon; tried with a real module, including call sound through the module's USB sound card |
| Windows 10 / 11 | Installer builds. Same as the Mac: the AT port through the vendor driver's COM port or WinUSB, the module's network adapter, ADB (installing into a module, noticing one installed). A missing driver is listed with what to do: Windows' own WinUSB driver set up by Modemist (one administrator approval), or the vendor's driver page. Cross-compiled only: not yet run on Windows or tried with a module |
| Android | APK builds and runs on the emulator with fake modules; not tried with a real module |
| Inside a module (ARMv7 Linux) | `modemist-cap`, a 4.8 MB static program; runs inside a module and serves the page over HTTPS |
| iPad / any browser | Reaches a module running Modemist inside over the module's USB network. Tried from a Mac browser, not yet from an iPad |

### Known limits

- A module in QMI mode gives the computer no network interface, so a
  Modemist running inside it cannot be reached. The setup wizard offers to
  switch to ECM.
- Windows: until the module's ADB interface has a driver (WinUSB), the app
  cannot see that Modemist already runs inside a module, and manages it from
  the computer too, so both read its SMS. The driver notice offers the fix.
- Installing into a module needs an `install:` section in its profile;
  only the QDC507 has one. What installing changes on it:
  [`module/README.md`](module/README.md).

## How it works

Two parts that speak the same API ([`docs/cap-api-v1.md`](docs/cap-api-v1.md)):

- **The capability** (`crates/cap`) manages one module through its AT port
  and serves the API and the page. It runs inside a module as
  `modemist-cap`, or inside the app as a library, one per module.
- **The app** (`crates/host` + `app/`, Tauri) finds modules, runs the setup
  wizard, installs the capability into modules that allow it, and sends
  each module's page to its capability: the one inside the module if there
  is one, its own otherwise.

| Path | What |
|---|---|
| `crates/` | the Rust workspace: AT sessions, parsers, SMS codec, profiles, archive, call sound, HTTP, the capability, the app's logic, a fake module |
| `app/` | the Tauri app (macOS, Windows, Android) |
| `web/` | the page (the app and the capability serve the same one) |
| `profiles/` | module profiles (YAML) and their tests |
| `module/` | what runs inside modules besides the capability (call sound helper, QDC507 files) |
| `tests/blackbox` | API v1 tests, run against any implementation |
| `third_party/` | parts from others, see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) |
| `legacy/` | the earlier Go version, frozen |

## Build

```bash
cargo test --workspace --exclude modemist-app
cargo run -p modemist-host --bin modemist -- serve --fake 3   # http://127.0.0.1:7280/ with three fake modules
```

The in-module program, the app and its installers:
[`docs/build.md`](docs/build.md).

## License

Modemist is licensed under the GNU General Public License v3.0 only
(GPL-3.0-only): see [`LICENSE`](LICENSE).

Parts from others keep their own licenses: see
[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md). Among them, MaVo's two
kernel modules for the QDC507 are included as binaries under GPL-2.0.
