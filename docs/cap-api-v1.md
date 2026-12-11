# Modemist capability interface v1

Status: v1 (2026-12-03). Implemented by `crates/cap` (capability) and
`crates/host` (app); the Go backend in `legacy/` passes the same tests
except `info`. The black-box tests in `tests/blackbox`
are the executable form of this document; where the two disagree, fix one
of them.

> 中文摘要：Modemist 分两块。**能力程序**（capability，Rust，一份代码）管一块模块：
> AT、状态、短信、通话、声音、模块设置，对外给一套 HTTP 接口。它有两种跑法：在模块里
> 单独跑（`modemist-cap`），或者当库带在 app 里（一块模块一个实例）。**app**（Tauri）管
> 找模块、向导、驱动、装程序、多块模块、本机设置；模块里有能力程序就连模块里的，没有就
> 用自己带的。网页只连 app 本机一个地址，app 按模块分路。本文定这套接口。

## 1. Roles

| Role | Does | Runs |
|---|---|---|
| **capability** | one module: AT, status, SMS + archive, calls, call sound (WebRTC), module settings (features, APN, radio); serves the HTTP API below | inside the module (`modemist-cap`, ARMv7 Linux), or inside the app as a library (one instance per module) |
| **app** | finding modules (USB, COM ports, Android USB), the setup wizard, drivers, installing the capability into a module, several modules, this computer's settings, tray / notifications | the user's computer or phone only |

Rules:

1. **One capability per module at a time.** If the module runs one, the app
   uses it and does not start its own (two would both read and delete SMS).
2. **The web page only talks to a capability's API**, the same API wherever
   the capability runs. In the app the page talks to the app's local address
   and the app routes each module's requests (§7).
3. **The capability knows nothing about the host**: no USB, no drivers, no
   USB-mode changes, no OS. It eats two pipes (§2).
4. **The app talks to a capability only through this API** (or, in process,
   the same calls), except for the setup wizard, which needs raw AT (§6.3).

## 2. Pipes

### 2.1 AT byte stream

A full-duplex byte stream to the module's AT interpreter. The capability
writes `AT…\r` and reads `\r\n`-framed answers and unsolicited lines.

| Where | What the stream is |
|---|---|
| inside the module | a character device (`/dev/smd8`, `/dev/smd11`, … on Qualcomm; to be found per platform) |
| app, macOS / Linux | a USB bulk interface opened by the app (libusb / nusb) or a tty (`/dev/cu.usbmodem…`, `/dev/ttyUSB…`) |
| app, Windows | the vendor driver's COM port, or the AT interface through WinUSB (bound by the app on request, see §6.2) |
| app, Android | a USB device file descriptor handed over by the Kotlin plugin |
| tests | a pseudo-terminal or `tcp://host:port` |

The stream may break (module restarts, USB unplugged). The library reports
`connected: false` and waits for a new stream (in process: the app hands one
over; `modemist-cap`: it reopens `--at` with back-off).

### 2.2 Call sound stream

Raw 8 kHz mono signed 16-bit little-endian samples, both directions on one
stream: what is read is the far end's voice, what is written goes to the far
end. 20 ms = 160 samples = 320 bytes. Inside a module it comes from the
program that taps the call audio; in the app from the module's USB sound card
(the app gives its instances a way to open it, `Config::sound_card`, used once
the module's audio template is `module_ready` on a USB card). No stream = no
call sound (`calls.audio.state` says why).

The stream is opened as soon as a call starts ringing or dialling, not when it
is answered (routing the call's sound inside the module can take seconds), and
closed when the call ends; the page's WebRTC connection is attached to it while
the call is answered and may come and go meanwhile without closing it. Frames
heard before the answer are dropped.

## 3. The program `modemist-cap`

```
modemist-cap --at /dev/smd8 --listen 192.168.225.1:7280 --data /data/modemist \
             [--sound-stream tcp://127.0.0.1:40100] [--keep-in-module] [--poll 5s]
```

| Flag | Meaning |
|---|---|
| `--at PATH\|tcp://H:P` | the AT stream (§2.1) |
| `--listen ADDR` | loopback, or one specific address (the module's USB network address). Never all addresses |
| `--data DIR` | archive (`modemist.redb`), certificates (`tls/`), pairing secret (`secret`). `:memory:` keeps nothing (tests) |
| `--sound-stream` | §2.2 |
| `--place module\|host` | what `info.place` says; default `module` unless `--listen` is loopback |
| `--keep-in-module` | do not remove archived SMS from the module |
| `--poll` | status refresh interval (default 5 s) |

When `--listen` is not loopback, the program serves HTTPS and plain HTTP on
the same port (first byte `0x16` = TLS), with its own root certificate
(§5.4).

## 4. Library (Rust, used by the app)

```rust
let inst = modemist_cap::Instance::start(Config {
    place: Place::Host,
    store: Store::open(path)?,          // or Store::memory()
    profiles: Profiles::builtin().with(user_profiles)?,   // Result: user profiles are checked
    sound: Some(sound_pipe),            // optional, §2.2
    keep_in_module: false,
    ..Default::default()
});
inst.attach(at_stream);                 // AsyncRead + AsyncWrite + Send; again after every reconnect
inst.detach();                          // module gone
let router: axum::Router = inst.router();   // the per-module API below, mounted by the app
let ev = inst.subscribe();              // same events as SSE, as values
inst.at().exec("AT+CFUN?", timeout).await  // raw AT through the same queue (wizard, §6.3)
```

The router serves the `/api/v1/modules/{id}/…` paths of §5 for its own
module and `/api/v1/info`, `/api/v1/modules`, `/api/v1/events` for itself;
the app mounts it behind its own aggregation (§7).

## 5. HTTP API v1

### 5.1 Common rules

- JSON in and out (`application/json; charset=utf-8`, `Cache-Control: no-store`).
- Errors: a non-2xx status with `{"error": "…"}` (plus fields noted below).
- Status codes: 400 bad request; 403 blocked command, pairing needed
  (§5.5), bad host or origin; 404 unknown module or item; 409 needs
  confirmation (`force`) or wrong state; 415 not JSON; 422 bad input;
  503 module not connected; 504 module did not answer in time; 502 the module
  answered with an error.
- **Security** (every request):
  - `Host` must be a loopback name or the one listening address; otherwise 403.
  - `Origin`, when present, must be the same host (http or https); otherwise 403.
  - Requests that change something (`POST`, `DELETE`) must carry
    `Content-Type: application/json` (`DELETE` excepted); otherwise 415.
  - No CORS headers, ever. `X-Content-Type-Options: nosniff`,
    `Referrer-Policy: no-referrer`.
- Times are RFC 3339 with offset.
- The module id is the first 4 bytes of SHA-256 of `imei:<IMEI>`, as 8
  hex digits. Without an IMEI the key is the caller's fallback: the app uses
  `usb:<BUS.ADDR>` (valid while plugged in), `modemist-cap` uses
  `serial:<--at path>`. It survives restarts and USB-mode changes and keeps the IMEI out of
  URLs.

### 5.2 Endpoints

`{m}` = `/api/v1/modules/{id}`.

| Method, path | Body | Answer |
|---|---|---|
| `GET /api/v1/info` | — | §5.3 |
| `GET /api/v1/modules` | — | `{"modules": [ModuleInfo], "devices": []}`; a capability lists its one module (once it has read the IMEI) |
| `GET /api/v1/events` | — | Server-Sent Events, §5.6 |
| `GET {m}/state` | — | State (§5.7) |
| `POST {m}/at` | `{"cmd", "timeout_ms"?, "force"?, "text"?}` | `{"command", "lines": [], "final", "ok", "prompted"?, "elapsed_ms", "error"?, "guard"?: {"level", "reason"}}` (level: `warning`, `danger`, `blocked`). 409 risky (resend with `force`), 403 blocked (IMEI writes) or AT disabled (§5.5), 400 not one line starting with `AT`, 503, 504 (`error: "timeout"`) |
| `GET {m}/sms` | — | SMSBox |
| `POST {m}/sms` | `{"to", "text"}` | the sent SMS; 400 missing / unsendable |
| `POST {m}/sms/{sid}/read` | `{}` | `{}`; 404 |
| `DELETE {m}/sms/{sid}` | — | `{}`; 404 |
| `GET {m}/features` | — | Features |
| `GET {m}/features/{name}` | — | Result `{"feature", "records": [{…}], "derived"?, "errors"?}`; 404 unknown feature |
| `POST {m}/features/{name}` | `{"variant"?, "params"?, "force"?}` | `{"commands", "responses", "reboot"?}`; 409 risky, 403 blocked, 400 bad params |
| `POST {m}/radio` | `{"on": bool}` | `{"radio": n}` (+CFUN read back) |
| `GET {m}/apn` | — | APN settings `{"cid", "type", "apn", "auth"?, "username"?, "password_set"?, "contexts": []}` |
| `POST {m}/apn` | `{"cid"?, "apn", "type"?, "auth"?, "username"?, "password"?}` | APN settings + `"restart_needed"`; 400 IMS / emergency context or bad text |
| `GET {m}/calls` | — | `{"current": CallState, "log": [CallRecord], "sim", "audio": AudioStatus, "sound": {"connected", "stats"?, "error"?, "module"?}}` |
| `POST {m}/calls` | `{"number"}` | `{"call": CallState}`; 409 a call is going on |
| `POST {m}/calls/answer` · `/hangup` | `{}` | `{"call": CallState}`; 409 nothing to answer / hang up |
| `POST {m}/calls/hold` | `{"hold": bool}` | `{"call": CallState}` (status `held` while on hold); 409 no answered / held call. AT+CHLD=2 or the profile's `voice.hold` |
| `POST {m}/calls/dtmf` | `{"keys"}` | `{}`; 409 no answered call, 400 bad keys |
| `POST {m}/calls/seen` | `{}` | `{}` |
| `DELETE {m}/calls/log/{cid}` | — | `{}`; 404 |
| `GET {m}/calls/audio[?refresh=1]` | — | AudioStatus `{"template"?, "state", "reason"?, "steps"?}` |
| `POST {m}/calls/sound` | `{"type": "offer", "sdp"}` | `{"type": "answer", "sdp"}` (WebRTC, PCMU 8 kHz); 400 bad offer |
| `DELETE {m}/calls/sound` | — | `{}` |
| `GET /cert`, `/cert/modemist-root.cer`, `/cert/modemist.mobileconfig` | — | only when serving HTTPS (§5.4) |
| `GET /` | — | the capability's web pages (status, SMS, calls, settings) |

Not in the capability (they belong to the app, §6): `setup`, `setup/apply`,
`setup/dismiss`, `sound-cards`, `calls/audio/setup`.

### 5.3 `info`

```json
{
  "program": "modemist-cap", "version": "0.1.0", "api": 1,
  "place": "module",              // "module" | "host"
  "module": "1a2b3c4d",           // id, "" until the IMEI is read
  "connected": true,
  "abilities": {"sms": true, "calls": true, "sound": true, "at": false, "https": true},
  "paired": false                 // this request carried the pairing secret
}
```

`abilities.sound` is false when nothing can carry call sound here (no sound
stream, and in the app no way to open sound cards); `abilities.at` says
whether `POST {m}/at` is open to this request (§5.5).

### 5.4 Certificates (inside a module)

Safari gives a page the microphone only over HTTPS, so a capability that
listens on a non-loopback address makes its own root once (ECDSA P-256,
20 years, name constraints: the listening /24 and DNS / email / URI only
`modemist.invalid`) and a site certificate for its address (IP SAN only,
1 year, renewed with < 30 days left). `/cert` explains installing it, and
offers `.cer` and an Apple `.mobileconfig`. Key files mode 0600.

### 5.5 Pairing (inside a module)

Any device plugged into the module can reach its address, so the raw AT
terminal is not open to everyone:

- At install the app writes a random secret (32 bytes, hex) to
  `<data>/secret` over ADB and keeps a copy on the computer.
- Requests with `Authorization: Bearer <secret>` are paired.
- `POST {m}/at` answers 403 `{"error": "pairing needed"}` unless paired.
  Everything else is open to pages on the module's address (status, SMS,
  calls, settings), as it is for the user holding the device.
- `place: host` (inside the app, loopback only): everything is open; the app
  is the only client.

### 5.6 Events

`text/event-stream`, one JSON object per event, `event:` = its `type`:

| type | fields | when |
|---|---|---|
| `modules` | `modules`: the list object `{"modules": [...], "devices": [...]}` | at subscribe and when the list changes |
| `state` | `module`, `state` | at subscribe (each module) and when anything in State changes |
| `urc` | `module`, `line` | each unsolicited line |
| `sms` | `module`, `sms`: SMSBox | when the message list changes |
| `call` | `module`, `call`: CallState | when the current call changes |

Every event has `time`. A comment line `: keepalive` every 15 s.

### 5.7 Shapes

Field names and meanings are those of the Go backend (legacy/README.md,
"Backend API"), unchanged:

- **ModuleInfo**: `id`, `connected`, `name`?, `model`?, `imei`?, `port`?,
  `usb`?, `profile`?, `last_seen` (+ `setup`? only from the app).
- **State**: `connected`, `device`?, `identity` {`manufacturer`, `model`,
  `revision`, `imei`, `iccid`}, `profile`? {`id`, `name`, `file`}, `sim`?,
  `radio`?, `radio_off_by_user`?, `signal` {`rssi_dbm`?, `ber`?, `rsrp_dbm`?,
  `rsrq_db`?, `ss_rsrp_dbm`?, `ss_rsrq_db`?, `ss_sinr_db`?}, `network`
  {`operator` {`name`?, `act`?, `act_name`?}, `lte`?, `nr`?, `cs`?
  ({`stat`, `name`}), `ims`? {`registered`, `voice`?, `sms`?, `ext`?}},
  `error`?, `data`? {`up`, `since`?, `contexts`: [{`cid`, `type`?, `apn`,
  `active`, `addrs`?, `dns`?, `ims`?}]}, `connected_at`?, `ready`? (true once the
  first round after connecting is done: status, SMS listing, call list, audio
  status),
  `registered_since`?, `updated_at`.
- **SMSBox**: `sim`, `storage` {`name`, `used`, `total`}, `auto_clean`?,
  `off`?, `messages`: [SMS], `error`?, `updated_at`.
- **SMS**: `id` (`m-<hash>` received / stored, `s-<n>` sent), `direction`
  (`in`/`out`), `status` (`received`, `draft`, `sent`, `report`), `unread`?,
  `peer`, `time`?, `text`, `parts`, `have`, `in_module`, `locations`?
  [{`storage`, `index`}], `error`?.
- **CallState**: `status` (`idle`, `incoming`, `dialing`, `alerting`,
  `active`, `held`, `other`), `direction`?, `number`?, `since`?, `calls`? [+CLCC
  entries], `log_id`?, `error`?.
- **CallRecord**: `id`, `direction`, `number`?, `started_at`,
  `answered_at`?, `ended_at`?, `result` (`ongoing`, `answered`, `missed`,
  `rejected`, `cancelled`, `busy`, `no_answer`, `failed`), `new`?.
- **Features**: `profile`?, `usb_modes`?, `usb_prefer`?, `features`:
  [{`name`, `doc`?, `source`?, `verified`, `query`, `variants`?, `params`?,
  `reboot`?, `saved`?, `level`?, `reason`?}].
  The list comes from the profile the capability matched, so it is empty
  (and `profile` absent) while it has none: also for a few seconds after a
  module comes back, while it reads the identity. A client reads it again
  when `state.profile` changes (a `state` event names the profile once it
  is matched).

`?` = omitted when empty / unknown. Lists that are part of the shape
(`messages`, `log`, `contexts`, `lines`, `records`) are `[]` when empty, never
`null` (the Go backend sometimes sends `null`; the tests accept it from Go). Clients must ignore fields they do not
know; new optional fields do not change `api`.

## 6. What stays in the app

### 6.1 Module profiles

A profile (YAML, `profiles/`) has two kinds of content:

- **capability part**: identity matching, status / feature queries and their
  parsers, settings (`set`), guard rules, `voice` template and parameters,
  `sms` / call quirks;
- **wizard part**: `wizard:` blocks, USB modes and `usb_prefer`, driver links.

The capability embeds the built-in profiles (converted at build time; it
carries no YAML parser at run time). The app reads YAML (built-in + the
user's directory) and passes user profiles to its in-process instances. For
a capability inside a module, user profiles are not supported in v1.

### 6.2 App-only API (served by the app, not the capability)

Same paths as the Go backend: `{m}/setup`, `{m}/setup/apply`,
`{m}/setup/dismiss`, `{m}/calls/audio/setup`, `/api/v1/sound-cards`, plus
the app's own (`/api/v1/app/…`: settings, install into module, drivers).

**Drivers (Windows).** A module on Windows needs a driver for its AT port
(nothing works without it) and, where Modemist can be installed into it,
for its ADB interface. What this computer lacks is listed as `drivers` on
the device in `GET /api/v1/modules` → `devices` (AT port missing: the
device is `no_at`) and on a connected module (ADB missing):

```json
{"key": "2C7C:0801/5&1A2B3C4D&0&3", "part": "at", "state": "no_driver", "interface": 2,
 "fixes": ["winusb", "download"], "url": "https://www.quectel.com/download/…", "source": "vendor", "note": "…"}
```

`part`: `at`, `adb`. `state`: `no_driver`; `no_guid` (WinUSB picked by hand
in Device Manager, without the interface GUID it needs); `other_driver` (a
driver Modemist cannot use). `fixes`, best first: `winusb` (the app binds
Windows' own WinUSB driver to that one interface and gives it an interface
GUID — Android's ADB GUID for ADB; an elevated copy of the app does it, so
Windows asks for administrator approval; nothing is downloaded), `download`
(the profile's `windows_driver` page), `update` (Windows Update's optional
updates, for drivers in the Microsoft catalogue), `devmgmt` (Device
Manager). WinUSB is only offered for the profile's documented AT
interface, never a guessed one.

`POST /api/v1/app/driver {"key", "part", "action", "confirm"}` does one of
the fixes (`winusb` needs `confirm: true`, else 409); 404 when that driver
is not missing, 409 when the action is not offered, 502 with the reason
when it failed (`administrator approval was declined`, …); 200
`{"ok": true, "message"}`. After `winusb` the device is looked at again: the
AT port opens, or (ADB) the module is placed again, now that ADB tells
whether Modemist runs inside it.

### 6.3 Raw AT for the wizard

The wizard needs commands the capability refuses without `force` and must
restart the module. It gets AT this way:

- module without a capability inside, or before installing one: the app's
  in-process instance's AT queue (`inst.at()`), so status polling and the
  wizard never interleave inside one command;
- module with a capability inside: the module's USB AT port, opened by the
  app directly (a different AT channel from the one inside the module).

## 7. How the app routes

1. The app finds a module (USB / COM / Android), opens its AT port, reads
   the IMEI → id.
2. **Is there a capability inside?** On the module's network interface the
   app asks `GET https?://<gateway>:7280/api/v1/info` (gateway = the
   module's address, usually `x.y.z.1`) and accepts it only if
   `info.module == id`. The network interface is found by USB bus and
   address (macOS `ioreg`, Linux sysfs) or by the device's instance ID
   (Windows: the network adapters under it, by SetupAPI and IP Helper).
   - Yes → the module's requests go there (HTTP reverse proxy, with the
     pairing secret). The app closes its own AT handle except for the wizard.
   - No, and this computer has never installed one in this module → the app
     starts its own instance on the AT port.
   - No, but the app installed one before (it keeps a note per module id),
     or ADB shows one installed → the module's NIC is probably not usable here (e.g. ECM on Windows): the
     app offers only management and says to switch the USB network mode; it
     does not start a second instance.
3. The page loads from the app's local server (`http://127.0.0.1:<port>/`),
   so it is same-origin with every API call and gets the microphone
   (localhost is a secure context).
4. `/api/v1/modules` = every module the app knows, each `ModuleInfo` with
   `place` (`module` / `app` / `none`) and the app's `setup` summary; with
   `place: module` also `web`, the capability inside (`http://<module>:7280`),
   which any device the module is plugged into reaches at the same address.
   `GET /api/v1/app/qr?text=…` gives a text (1 to 1024 bytes) as a QR code
   (SVG); the About page shows `<web>/cert` that way, for phones and iPads.
   `/api/v1/events` = all instances' events merged (in process: their
   channels; inside a module: an SSE client per module).
5. Call sound: the app forwards the WebRTC offer / answer; the media flows
   directly between page and module (the module's address is reachable from
   the computer).
6. Remote access (§7.1).

### 7.1 Remote access (the app only; `crates/host/src/remote.rs`)

Off until turned on. The home router forwards one port (default 7443, TCP
and UDP) to the computer; the app then serves the same page and API there
to phones outside:

- **HTTPS only**, with a certificate the app signs for the domain set in the
  settings (a root whose name constraints allow that domain and no IP
  address; `modemist_certs::Store::open_domain`). Phones install it once from
  `https://<domain>:<port>/cert` (same files as §5.4). Plain HTTP on the
  port gets a redirect to HTTPS. The Host must be the domain (else 421).
- **API key**: made by the app (`mk_` + 32 letters and digits), shown in
  its settings. The page asks for it on the first 401 that says
  `"remote": true`; `POST /api/v1/remote/login {"key"}` sets it as an
  HttpOnly, Secure, SameSite=Strict cookie (`Authorization: Bearer <key>`
  works too); `POST /api/v1/remote/logout` clears it. Five wrong keys from
  one address: 429 for ten minutes. A new key logs every phone out. Without
  the key only the page shell (`/`, `/sw.js`, the manifest, the icons), the
  certificate files and login answer.
- Requests that pass are handed to the app's local router as if they came
  from the computer (Host and Origin rewritten after checking that Origin,
  if any, is `https://<Host>`; the key, cookies and Referer removed). Answers
  carry `x-modemist-remote: 1`. Refused remotely (403 `not available
  remotely`): `{m}/at`, `{m}/calls/audio/setup`, `{m}/setup/apply`,
  `/api/v1/app/modules/…`, `/api/v1/app/driver`, `POST /api/v1/app/prefs`,
  `/api/v1/app/remote…`.
- **Call sound**: the answer to `POST {m}/calls/sound` gets its candidates
  replaced by the computer's public addresses on the same port over UDP:
  the domain's global IPv4 addresses (the forwarded port) and the computer's
  global IPv6 addresses. UDP arriving there is passed on to the answer's
  first real candidate (the app's own WebRTC on loopback, or the capability
  inside the module) and back, one upstream socket per phone address, like a
  port forward; DTLS/SRTP stay end to end. One call at a time. 502 when
  there is no public address.

Settings (local only): `GET /api/v1/app/remote` →
`{"enabled", "domain", "port", "key", "running", "error", "url", "cert":
{"name", "fingerprint"} | null, "public_v4": [...], "public_v6": [...]}`;
`POST /api/v1/app/remote {"enabled"?, "domain"?, "port"?}` (port 1024–65535,
not 7280; enabling needs a domain) restarts the listener and answers the
same; `POST /api/v1/app/remote/key` makes a new key. Kept in
`<app data>/remote/remote.json` (mode 0600) with the certificates in
`remote/certs/`. `modemist serve --remote DIR` does the same without a
window.

## 8. Differences from the Go backend (`legacy/`)

| | Go `modemist serve` | capability v1 |
|---|---|---|
| modules per process | all on this computer (hub) | one |
| `info` | — | new |
| setup, sound cards, audio setup | in the backend | app only |
| pairing | — | inside a module, for `at` |
| archive | bbolt | redb (same content, new file) |
| profiles | YAML at run time | built in, converted at build time |
