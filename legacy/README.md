# Modemist (Go, legacy)

> **Frozen (2026-12-03).** This is the earlier Go version, kept as a
> reference and as a second implementation for the black-box tests
> (`MODEMIST_IMPL=go cargo test -p modemist-blackbox`). New work happens in
> the Rust workspace at the repository root. Build here with
> `cd legacy && go build ./cmd/modemist`.

Tools for USB cellular modules (4G / 5G): find the module, find its AT port,
and talk to it — without vendor drivers on macOS, Linux and Android.

> **Status: early (M0 done, M1 started).** A command-line tool and a local
> backend with a small developer page. Nothing has been tested on a real
> module yet; module data comes from vendor documents.

## How it is put together

- **All AT logic lives in Go**: finding the module, the AT session, parsing,
  module profiles, safety rules. The same Go code is meant to run as a
  desktop backend, inside a module that allows it, on OpenWrt, and inside the
  Android app (gomobile).
- **One web UI (a PWA)** talks to that backend over HTTP. On an iPad it is
  installed as a PWA; on desktop and Android it sits in a thin native shell
  (WebView + tray / notifications / USB permission).
- Today there is the backend (`modemist serve`) and a developer page; the
  real PWA and the shells come next.

[中文说明在下面](#中文说明)

## What works now

- `modemist list` — lists USB cellular modules, their interfaces, and which
  interface is (or may be) the AT port. `--probe` sends `AT` to find out.
- `modemist at CMD ...` — sends commands and prints the answers.
- `modemist term` — an interactive AT terminal that also shows unsolicited
  lines (`+CMTI`, `RING`, …) and handles the SMS `> ` prompt.
- `modemist serve` — the backend: runs every module plugged into this
  computer (each told apart by its IMEI, so it keeps its identity across
  reboots and USB mode changes), reads status with standard 3GPP commands,
  and serves an HTTP API plus a developer page at `http://127.0.0.1:7280/`.
- `modemist setup` — the setup wizard: checks each module for this computer
  with read-only commands (radio, SIM, network, IMS registration, USB network
  mode, automatic connection, whether this computer got a network
  interface) and prints what it suggests. `--apply` asks about each
  suggestion, writes only what differs, restarts the module once and checks
  again. The same checks run by themselves in `serve` when a module is
  plugged in; its page has the same controls.
- `fakemodem` — a fake module on a pseudo-terminal, and `serve --fake N` /
  `setup --fake N` — N fake modules on a fake USB bus (the second one fresh
  from the shop, the third with an IoT SIM that needs an APN; they restart
  like real ones), for development without hardware.

## Build

macOS:

```bash
brew install libusb
go build ./cmd/modemist
```

Linux: install `libusb-1.0-0-dev` and `pkg-config`, then `go build ./cmd/modemist`.

Go 1.25 or newer.

Windows: `GOOS=windows CGO_ENABLED=0 go build ./cmd/modemist` builds without
libusb. It reaches a module through the COM port that the vendor's driver
creates for its AT interface (no driver: the module is listed with the
driver's download link). This has not been run on Windows yet.

## Use

```bash
./modemist list --probe
./modemist at ATI 'AT+CSQ' 'AT+QENG="servingcell"'
./modemist term
```

Options for `at` and `term`:

| Option | Meaning |
|---|---|
| `--dev VID:PID` or `--dev BUS.ADDR` | pick a device (needed with several modules, or a vendor not in the built-in list) |
| `--if N` | use USB interface N, skip probing |
| `--tty PATH` | use a serial device instead (CDC ACM modules: `/dev/cu.usbmodem…`, `/dev/ttyACM…`; Linux `/dev/ttyUSB…`) |
| `--timeout 30s` | how long to wait for a final result (default 10 s) |
| `--force` | send commands flagged as dangerous without asking |
| `--sms-text TEXT` | (`at`) text to send when the module asks with `> ` |
| `--trace` | print raw bytes to stderr |

`serve` and `setup` take every module plugged in; `--dev`, `--if` and
`--tty` limit them to one. `--host macos|windows11|windows10|linux|android|openwrt`
sets up for another kind of computer than this one.

Without hardware:

```bash
go run ./cmd/fakemodem          # prints a path such as /dev/ttys012
./modemist term --tty /dev/ttys012
./modemist serve --fake 2 --db :memory: --open
./modemist setup --fake 2 --apply
```

## Backend API (`modemist serve`)

Each module has a short id (a hash of its IMEI, so the IMEI is not in
URLs); it stays the same when the module restarts or changes USB mode.

| Endpoint | What it does |
|---|---|
| `GET /api/v1/modules` | the modules (connected or not since they were seen) and other plugged-in devices that cannot be used (in use by another program, flashing mode, no AT port, no driver). Each module carries a setup summary: whether network and SMS work, and `attention` when the app should bring the wizard up (first time on this computer, or suggestions) |
| `GET /api/v1/events` | Server-Sent Events for all modules, each naming its module: `modules` when the list changes, `state` when anything changes, `urc` for unsolicited lines, `sms` when the message list changes, `call` when the current call changes, `setup` when the wizard's report changes |
| `GET /api/v1/modules/{id}/state` | connection, identity (maker, model, firmware, IMEI, ICCID), SIM, radio, signal (RSSI, LTE RSRP/RSRQ, NR RSRP/RSRQ/SINR), operator, registration and IMS registration |
| `POST /api/v1/modules/{id}/at` | `{"cmd": "AT+CSQ", "timeout_ms": 10000, "force": false, "text": ""}` runs one command. Risky commands return 409 until resent with `force`; IMEI writes return 403 |
| `GET /api/v1/modules/{id}/sms` | the current SIM's messages: what is in the module plus the archive (long messages joined), sent messages, and module storage use |
| `POST /api/v1/modules/{id}/sms` | `{"to": "10086", "text": "..."}` sends; long and Chinese text is split into parts automatically |
| `POST /api/v1/modules/{id}/sms/{sid}/read` | clears the "new" mark |
| `DELETE /api/v1/modules/{id}/sms/{sid}` | deletes the message (all its parts) from the module and the archive |
| `GET /api/v1/modules/{id}/features` | what the module's profile offers (and its USB modes) |
| `POST /api/v1/modules/{id}/radio` | `{"on": false}` turns the radio off (airplane mode, `AT+CFUN=4`; the SIM, stored messages and AT keep working), `{"on": true}` back on (`AT+CFUN=1`). Turned off this way, the wizard notes it instead of suggesting to undo it, and the summary's `network` is `off` |
| `GET /api/v1/modules/{id}/calls` | the current call (`status`: idle, incoming, dialing, alerting, active, other; direction, number, since), the SIM's call log (newest first: in / out, number, started / answered / ended, `result`: answered, missed, rejected, cancelled, busy, no_answer, failed; missed calls marked `new`) and the profile's call-audio template (`audio`) |
| `POST /api/v1/modules/{id}/calls` | `{"number": "10086"}` dials (`ATD<number>;`); 409 while a call is going on |
| `POST /api/v1/modules/{id}/calls/answer` · `/hangup` | answer (`ATA`) · hang up (the profile's command, else `AT+CHUP`, else `ATH`) |
| `POST /api/v1/modules/{id}/calls/dtmf` | `{"keys": "1#"}` during an answered call (`AT+VTS`) |
| `POST /api/v1/modules/{id}/calls/seen` · `DELETE /api/v1/modules/{id}/calls/log/{cid}` | clear the "new" mark of missed calls · delete a log entry |
| `GET /api/v1/modules/{id}/calls/audio` | how far the call sound is: the profile's template and `state` (not_described, unsupported, not_built, needs_setup with `steps`, module_ready, error) with the reason; `?refresh=1` reads it again |
| `POST /api/v1/modules/{id}/calls/sound` · `DELETE …/calls/sound` | `{"type": "offer", "sdp": "…"}` → `{"type": "answer", "sdp": "…"}`: the page's WebRTC connection for the call sound (one per module; a new one replaces the old) · close it |
| `GET /api/v1/sound-cards` | this computer's sound cards (macOS so far): id, name, inputs / outputs, USB IDs |
| `POST /api/v1/modules/{id}/calls/audio/setup` | `{"steps": ["usb_audio"], "confirm": true}` sends one-time steps (e.g. turning on the module's USB sound card); risky ones return 409 until `confirm`; `restart_needed` when the module must restart |
| `GET /api/v1/modules/{id}/apn` | the data context: `cid`, `type`, `apn`, login (`auth`: none / pap / chap / pap_chap, `username`; the password is never returned) and every context, IMS / emergency ones marked |
| `POST /api/v1/modules/{id}/apn` | `{"apn": "cmiot", "type": "IPV4V6", "auth": "pap", "username": "...", "password": "..."}` writes the APN (`AT+CGDCONT`) and, when `auth` is given, the login (the profile's `apn_auth`, e.g. Quectel `AT+QICSGP`, else `AT+CGAUTH`). `cid` defaults to the data context; IMS / emergency contexts are refused (400). Takes effect after the module reconnects (`restart_needed`) |
| `GET /api/v1/modules/{id}/features/{name}` | runs a feature's query: parsed records, e.g. `serving_cell`, `antennas`, `bands` (`kind: locked` and `kind: supported` per network type, so a band picker can list what the module has) |
| `POST /api/v1/modules/{id}/features/{name}` | `{"variant": "lte", "params": {"bands": [1, 3]}, "force": false}` changes a setting; risky ones return 409 until resent with `force` |
| `GET /api/v1/modules/{id}/setup` | the setup wizard's latest checks; `?refresh=1` checks now |
| `POST /api/v1/modules/{id}/setup/apply` | `{"items": ["ims", "usb_mode"], "inputs": {"apn": "cmiot"}, "force": false}` applies those suggestions in the background (progress in `setup` events); 409 lists the risky ones to confirm; 422 names an input that is missing or not accepted |
| `POST /api/v1/modules/{id}/setup/dismiss` | `{"item": "ims", "hide": true}` — "don't show again" for this module on this computer (`<config dir>/Modemist/setup.json`) |

Calls use the standard 27.007 commands (`ATD`, `ATA`, `AT+CHUP`, `AT+VTS`,
`AT+CLIP=1` for the caller's number). The call list from `AT+CLCC` is the
truth: a command answering `OK` only means the module took it, and `RING`,
`+CLIP`, `NO CARRIER`, `BUSY` and `NO ANSWER` make the list be read again
sooner; while a call is going on it is read every second, and two empty
reads in a row end the call. One voice call at a time is handled (held,
waiting or several calls show as `other`: only hanging up). The call log is
kept in the archive, per SIM, like messages.

The call sound goes through an audio template that the module's profile
names (`voice.audio`, see profiles/README.md). After every connect the
template sends what the module forgets and reports how far it is; one-time
changes (such as turning on the module's USB sound card) are offered as
steps the user confirms. Written so far: `none` and `uac_at`.

The sound reaches the user through the web page: the page opens a WebRTC
connection (`POST …/calls/sound`) with its microphone (`getUserMedia` with
echo cancellation) and plays what comes back. While a call is answered, the
connection carries it: on the wire G.711 μ-law (PCMU, 8 kHz), which every
browser speaks, so there is no codec library; WebRTC only uses the loopback
address. On the module side the sound comes from the module's USB sound
card on this computer (CoreAudio, matched by the module's USB IDs; macOS
only so far) or, with `serve --fake`, from a test loopback that plays back
what it hears half a second later, with a beep every two seconds.

**Inside a module.** The box is used on the go, plugged into an iPad,
laptop or phone, and an iPad cannot run Modemist or reach the module's AT
port. So on modules that can run a program (root), a copy of Modemist runs
inside the module and carries everything, the call sound with WebRTC
included:

```
modemist serve --in-module --listen 192.168.225.1:7280 --sound-stream tcp://127.0.0.1:40100
```

- `--in-module` lets `--listen` be the module's own USB network address
  (never all addresses) and uses that address for WebRTC too.
- `--sound-stream` takes the call sound as raw 8 kHz 16-bit samples from
  whatever taps it inside the module (a local TCP port or a file).
- The copy on a computer finds the module's copy (`x.y.z.1:7280` on the
  module's network interface, matched by the module id, or
  `--module-backend`) and passes the page's sound request on: the sound then
  goes straight between page and module. Without a copy inside, the computer
  carries the sound itself (the module's USB sound card).
- HTTPS: Safari only gives a page the microphone over HTTPS, so the copy
  inside the module makes its own root certificate once (`--tls-dir`,
  default `<config dir>/Modemist/tls`; the key stays there, mode 0600) and
  a site certificate for its address, renewed a month before its year runs
  out. The root may only vouch for the module's /24 and no DNS names, so a
  leaked key cannot impersonate other sites. One port serves both:
  `http://192.168.225.1:7280/cert` explains the install and offers the
  certificate (an Apple profile for iPad / iPhone / Mac, a `.cer` for
  others); after installing it and turning on full trust (Settings >
  General > About > Certificate Trust Settings) the page is
  `https://192.168.225.1:7280/`. Plain HTTP keeps working for the copy on
  a computer.

Status uses only standard commands (`+CSQ`, `+CESQ`, `+COPS?`, `+CEREG?`,
`+C5GREG?`, `+CREG?`, `+CIREG?`, `+CPIN?`, `+CFUN?`, `+CGMI/+CGMM/+CGMR/+CGSN`,
ICCID via `+CRSM`, the data connection via `+CGACT?`, `+CGDCONT?` and
`+CGCONTRDP`). What a module does not support is left empty.

SMS uses only 27.005 PDU mode (`+CMGF=0`, `+CPMS`, `+CMGL=4`, `+CMGR`,
`+CMGS`, `+CMGD`) and asks the module to announce new messages with `+CMTI`
(`+CNMI=2,1,0,0,0` if it was set differently). A new message is read on its
own with `+CMGR`; the whole storage is listed only on connect, after a
delete and every 10 minutes, to notice messages deleted by something else.
Once a received message is safely in the archive, it is removed from the
module (modules keep only 100–200): its slot is read again and deleted with
`+CMGD=<index>,0` only if it still holds exactly that message, one try per
part. `--keep-in-module` turns this off; with `--db :memory:` it never
happens.
On 5G SA networks SMS usually needs IMS. The setup wizard judges IMS by
whether it registered (`+CIREG?`), not by the switch, and offers to switch
it on only when it did not register.

### Setup wizard

The checks, in order: module and profile, radio (`+CFUN`; not switched on
when the module is hot), SIM, network (after a minute without service it
offers to undo band / network-type locks where the profile can), IMS (about
30 s after registering), USB network mode (kept when this computer can use
it, otherwise the profile's `usb_prefer` for this system), automatic
connection (only in ECM / NCM / RNDIS, where the module dials), the
module's data connection (`+CGACT?`; if it has not come up 30 s after
registering, it asks for the APN, which is the one fix that needs typing),
any other `wizard:` block in the profile (e.g. which port gets new-message
reports), SMS (readable, module storage, removed once archived), and finally
whether this computer has a network interface from the module with an
address, which is what "network works" means (macOS via `ioreg`, Linux via
sysfs, matched by USB address so two modules of the same model are told
apart; Windows by VID / PID). Nothing is written without confirmation; values that are
already right are never written; changes that need a restart are sent
first and the module is restarted once.

### Message archive

`serve` keeps a copy of every message in a [bbolt](https://github.com/etcd-io/bbolt)
file (`--db`, default `~/Library/Application Support/Modemist/modemist.db` on
macOS, readable by you only; `--db :memory:` keeps nothing):

- Received messages are moved: once archived they are removed from the
  module (see above). A message deleted from the module by something else
  stays in the archive too.
- Parts are stored by the hash of their PDU, so reading the same message
  again writes nothing; long messages are joined when read.
- Messages are kept per SIM (by ICCID). The module's own storage keeps
  messages across SIM swaps; those stay with the SIM that received them.
- Read marks and sent messages are stored too, so a restart loses nothing.
- Only one `serve` can use a file at a time.

The backend listens on loopback only. Because any web page can send requests
to `127.0.0.1`, it rejects requests whose `Host` is not a loopback name (DNS
rebinding), whose `Origin` is another site, and command requests that are not
`application/json` (cross-site form posts).

## How the AT port is found

1. Only devices from known module vendors are probed automatically
   (Quectel, Fibocom, SIMCom, Telit, Sierra, Qualcomm, Huawei, ZTE, MeiG,
   UNISOC). Anything else needs `--dev`, so `AT` is never sent to an Arduino
   or a printer by accident.
2. On Qualcomm / UNISOC modules the AT port is a vendor-specific (class `ff`)
   interface. The OS has no driver for it, so Modemist claims it from user
   space through libusb. It never touches interfaces the OS uses (ECM / NCM
   network), never changes the USB configuration and needs no root.
3. If the module is in the built-in table, its documented AT interface is
   tried first; otherwise every vendor-specific serial interface is tried in
   order, DIAG last, ADB never.
4. Modules whose AT port is a standard CDC ACM serial port already have an OS
   driver: open them with `--tty`.

## Safety

Some commands can make a module unreachable from the computer (wrong
`usbcfg`, Fibocom USB modes without an AT port, …), drop service (cell lock)
or wear flash. `at` refuses them without `--force`; `term` asks you to type
`yes`. Commands that change the IMEI are never sent.

## Module profiles

Module-specific commands live in YAML files under [`profiles/`](profiles/README.md),
one per module, so adding a module needs no Go code. Built in (from vendor
manuals and community recordings; only the DJI QDC507's answers have been
checked on a real module so far):

| Profile | Module | Features |
|---|---|---|
| `quectel-rm520n` | Quectel RM520N-GL / RM530N | serving cell, per-antenna signal, temperature, band lock, network mode, SA/NSA, SIM slot, USB mode, auto dial, IMS, reboot, power off |
| `quectel-rm500q` | Quectel RM500Q-GL / RM502Q | same, without auto dial |
| `quectel-rm500u` | Quectel RM500U / RG500U (UNISOC) | serving cell, band lock (+ reset), network mode incl. SA / NSA only, SIM slot, USB mode, auto dial, IMS, reboot, power off |
| `fibocom-fm150` / `fibocom-fm160` | Fibocom FM150 / FM160 | serving + neighbour cells, band lock, network mode, temperature, SIM slot, USB mode, auto dial, reboot, power off |
| `fibocom-fm650` | Fibocom FM650 (UNISOC) | same as FM150, plus IMS state |
| `dji-qdc507` | DJI QDC507 4G module (Quectel EC25 class), as `2ca3:4006` or `2c7c:0125` (picked by `AT+CGMM`, since other EC2x modules use that Quectel ID too) | serving cell, temperature, LTE band lock (bitmask), network mode, USB net type, USB config (read), IMS, VoLTE flag, reboot, power off — readings, band lock and network mode checked on a real module (its firmware cannot set B66 / B71, so band lock stops at B64) |
| `modiq-mq5` (board) | Modiq MQ5 adapter | airplane-pin enable (Fibocom), for a later manual setting |

Your own profiles go in `~/Library/Application Support/Modemist/profiles/`
(macOS); `modemist profile check` / `profile test` validate them.

## Contributing

Module support is meant to grow by contributions: a module profile plus a
recording of real command / response pairs that the parsers are tested
against. Before sharing a recording, remove IMEI, ICCID, IMSI, phone numbers,
SMS text and cell IDs. Vendor manuals are copyrighted; link to them instead
of adding them to the repository.

## License

GPL-3.0-only, like the rest of the repository: see [`LICENSE`](../LICENSE).

---

## 中文说明

Modemist：给 USB 蜂窝模块（4G / 5G）用的工具。插上就能找到模块和它的 AT 口，在 Mac、Linux、安卓上不用装驱动。

结构：AT 逻辑全在 Go 里（桌面后台、模块里、OpenWrt、安卓 app 里都是同一份）；界面是一份网页 PWA，iPad 上装成 PWA，桌面和安卓套一个薄壳子。

**现在很早期（M0 完成，M1 刚开始）**：有命令行工具和后台程序（带一个调试页面），**只在一块大疆 QDC507 上测过**，其他模块的资料都来自厂家文档。正式的网页界面和各平台壳子是下一步。

- `modemist list --probe`：列出模块、各个接口，发 `AT` 找出 AT 口。
- `modemist at ATI 'AT+CSQ'`：发命令、打印回复。
- `modemist term`：交互式 AT 终端，能看到 `+CMTI`、`RING` 这类主动上报，发短信时会接住 `> ` 提示。
- 模块档案：每款模块一个 YAML 文件（`profiles/`），写这款模块用什么命令查小区、天线、温度，怎么锁频段、切卡槽、切 USB 模式等，加新模块不用改代码。现在有 RM520N、RM500Q、RM500U、FM150、FM160、FM650、大疆 QDC507（4G），加 Modiq 转接板的设置；都来自手册和社区记录。QDC507 的读数、锁频段和网络模式已在真模块上核过（这版固件写频段只认前 64 位，B66/B71 设不了），其他几款还没上真模块。自己的档案放 `~/Library/Application Support/Modemist/profiles/`，用 `modemist profile check / test` 检查。
- Windows 版（`CGO_ENABLED=0` 编）不用 libusb，经厂家驱动出的 COM 口找模块，没装驱动的会列出来并给下载地址；还没在 Windows 上跑过。
- `modemist serve`：后台程序。这台电脑插的所有模块都管（按 IMEI 认，重启、切 USB 模式后还是同一块），用标准 3GPP 命令读状态、收发短信（中文、长短信自动拆分 / 拼接），在 `http://127.0.0.1:7280/` 提供接口和一个调试页面（顶上点哪块看哪块）。只听本机，会挡掉别的网站借浏览器发来的请求。
- `modemist setup`：设置向导。只用读的命令按这台电脑查一遍（射频、SIM、注册、IMS 注册上没有、USB 网卡模式、自动拨号、电脑上出没出网卡），列出建议；加 `--apply` 逐条问你，值一样的不写，要重启的攒到最后重启一次，回来再查一遍。`serve` 里插上就自动查，调试页上能勾选应用、点"不再提示"（记在这台电脑上）。
- 短信存档：每条短信（收到的、发出的）都存一份到本地 bbolt 文件（`--db`，Mac 上默认 `~/Library/Application Support/Modemist/modemist.db`，只有你能读）。在别处被删的也会留在存档里；按 SIM 卡（ICCID）分开存，换卡不会混；已读状态和发件记录重启不丢。来新短信只读那一条，全量核对只在连上、删除后和每 10 分钟各一次。收到的短信写进存档以后，就从模块里删掉（重读那个位置、内容一致才删，跟 SimHolder 一样），`--keep-in-module` 可以关；存档不落盘时不删。5G SA 网络下收短信多半要 IMS，设置向导看 IMS 实际注册上没有，没注册上才建议开。
- `go run ./cmd/fakemodem`：在伪终端上假装一个模块，没有实物也能开发；再用 `modemist term --tty <它打印的路径>` 连上去。`serve --fake 2` / `setup --fake 2` 是两块假模块（第二块是刚买的状态，重启会像真模块一样掉线再回来）。

编译：Mac 上先 `brew install libusb`，再 `go build ./cmd/modemist`。要 Go 1.25 以上，Windows 还不支持。

会让模块失联、断网或者磨 flash 的命令，`at` 不加 `--force` 不发，`term` 要你输入 `yes` 才发；改 IMEI 的命令一律不发。

许可：GPL-3.0-only，跟仓库其他部分一样，见 [`LICENSE`](../LICENSE)。
