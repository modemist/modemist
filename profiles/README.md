# Module profiles

A profile tells Modemist how to talk to one module (or a family): which AT
commands give which information, how to read the answers, how to change
settings, which USB modes exist and what is risky. Adding a module means
adding a YAML file here — no code, no rebuild if you drop it in your own
profile directory.

Modules without a profile still work with the standard 3GPP commands
(signal, operator, registration, SMS). A profile only adds things.

## Where files live

| Place | What |
|---|---|
| `profiles/<vendor>/<model>.yaml` in this repository | built into the program |
| `profiles/<vendor>/<model>.test.yaml` | answers recorded from the module (or the manual) and what the profile must make of them |
| `profiles/<vendor>/_<platform>.yaml` | an abstract base shared by a family (`abstract: true`) |
| `profiles/boards/*.yaml` | settings that only make sense on a particular adapter board |
| `<config dir>/Modemist/profiles/` (macOS: `~/Library/Application Support/Modemist/profiles/`) | your own files; same `id` replaces a built-in profile |

Check and test a file before using it:

```bash
modemist profile check my-module.yaml
modemist profile test my-module.test.yaml   # loads my-module.yaml next to it
modemist profile list
```

## A profile file

```yaml
schema: 1
id: quectel-rm520n                 # lower case, unique
name: Quectel RM520N-GL / RM530N-GL
extends: quectel-qualcomm          # optional: start from another profile
match:
  usb: ["2c7c:0801"]               # VID:PID (hex); usb_modes PIDs of the same vendor also match
  model: "RM5[23]0N"               # regexp on the AT+CGMM answer
usb_modes:                         # what AT+…usbnet / GTUSBMODE values mean
  - {value: 1, name: ECM, net: ecm, pid: "0801", at_interface: 2}
usb_prefer: {macos: 1, windows: 2} # which usb_modes value suits which host
windows_driver: {url: https://…, source: vendor, note: …}
install: {at: /dev/smd9, …}       # optional: running Modemist inside the module (see below)
guards:                            # extra risks for this module (cannot lower built-in ones)
  - {match: '^AT\+QCFG="USBNET",3', level: danger, reason: …}
enums:                             # lookup tables used by fields
  nr_bw: {0: 5, 1: 10, 12: 100}
features:
  serving_cell: …
```

`extends` copies the parent; the child's features, enums and usb_prefer
entries replace the parent's ones with the same name, guards / sources are
added, `features: {name: null}` removes an inherited feature.

## Features

```yaml
features:
  sim_slot:
    doc: Active SIM slot
    source: manual          # manual, community or inferred
    verified: false         # set true once it worked on a real module
    query:                  # commands that read the state
      - cmd: AT+QUIMSLOT?
        lines: [{regex: '^\+QUS?IMSLOT:\s*(\d+)', fields: [slot:int]}]
    set:                    # variants -> command(s); {name} = a checked parameter
      default: AT+QUIMSLOT={slot}
    params:
      slot: {type: int, values: [1, 2]}
    reboot: false           # takes effect only after a reboot
    saved: true             # survives a reboot
    level: warn             # warn / danger: the UI asks before applying
    reason: Switching very often wears the module's flash.
```

Feature names the UI knows: `serving_cell`, `antennas`, `temperature`,
`bands`, `network_mode`, `nr5g_mode`, `sim_slot`, `sim_detect`, `usb_mode`,
`auto_dial`, `ims`, `reboot`, `poweroff`, `apn_auth` (the APN login, params
`cid`, `pdp` 1/2/3, `apn`, `username`, `password`, `auth` 0–3; without it
Modemist uses the standard `AT+CGAUTH`). Other names are shown generically.

### Setup wizard

A feature can tell the setup wizard what "already right" looks like and
which set variant fixes it:

```yaml
  auto_dial:
    query: …
    set: {"on": …, "off": …}
    wizard:
      ok: {enabled: 1}   # a record with these values = already right (a list = any of them)
      fix: "on"          # the variant that makes it right
      params: {}         # parameters for that variant, if it takes any
```

When the wizard looks at a feature is decided in Go, by name:

| Feature | When |
|---|---|
| `ims` | only when `AT+CIREG?` says IMS is not registered; `ok` = the switch is already forced on |
| `auto_dial` | when the USB mode is ECM, NCM or RNDIS (the module dials and hands out addresses) |
| `bands`, `network_mode` | only when the module found no service; `ok` may be left out |
| `usb_mode` | needs no block: the wizard compares `usb_modes` with what this computer can use and offers `usb_prefer` |

A block on any other feature shows up as an "other suggestion". A setting
is written only when it differs, and only after the user confirms.

Records of `serving_cell` should use these field names: `rat` (LTE / NR),
`role` (serving / neighbour / status), `state`, `duplex`, `mcc`, `mnc`,
`cell_id`, `pci`, `tac`, `arfcn`, `band`, `bw_mhz`, `rsrp`, `rsrq`, `sinr`,
`rssi`, `scs_khz`, `tx_power_dbm`. Modemist derives the mode (LTE / NSA /
SA) from them. `antennas` records: `metric`, `rat`, `rx0` … `rx3`.
`temperature`: `sensor`, `celsius`. `bands`: `kind` (locked / supported),
`rat`, `bands`; give `supported` too (a query, or fixed records), so the
app can list the bands to pick from.

### Calls (`voice`)

A top-level `voice:` section says how calls work on the module:

```yaml
voice:
  audio: uac_at            # uac_at, pcm_serial_at, root_uac_route, root_program, none
  reason: ""               # with none: why calls are not offered (shown to the user)
  source: manual
  verified: false
  hangup: ATH              # default AT+CHUP (then ATH)
  hold: AT+CHLD=2          # hold / take back the one call; default AT+CHLD=2
  dtmf: AT+VTS="{digit}"   # one key; default AT+VTS={digit}
```

`audio` names the built-in template that carries the call sound (USB sound
card switched on by AT, raw sound over a USB serial port, root + route to
the module's sound card, root + a program inside the module, or not
supported). Each template's own settings go in the same section. A child
profile's `voice` replaces the parent's whole section.

| Template | State | Settings |
|---|---|---|
| `none` | written | none (`reason` is shown) |
| `uac_at` | written (module side) | `usb_config`: the AT command that reads the USB composition (`"<name>",<VID>,<PID>,<switch>,…`); `usb_audio_field`: which switch after VID and PID is USB audio (1-based); `each_boot`: commands sent after every connect; `check`: `{command, want}` read back afterwards |
| `pcm_serial_at`, `root_uac_route`, `root_program` | not written yet | — |

`uac_at` offers turning the USB-audio switch on as a risky one-time step:
the command is built from the composition just read with only that switch
changed, and the module must restart.

## Running inside the module (`install`)

Only for modules where Modemist was tried inside a real one. Everything
that differs per module (and per firmware) is written here, nothing of it
is in the code:

```yaml
install:
  at: /dev/smd9                    # the AT channel inside (required): a device, or tcp://127.0.0.1:PORT
                                   # when the vendor's AT router serves one (FM650: atrouter, port 50000)
  dir: /data/modemist              # writable, survives restarts (default)
  iface: bridge0                   # carries the module's USB network address (default);
                                   # several, space-separated, are tried in order (FM650: "sipa_usb0 tether")
  prepare: "…"                     # shell, before the capability starts (e.g. stop a vendor daemon)
  autostart: "…"                   # shell that hooks the boot script in; empty = not known yet
  urc_port: all                    # variant of this profile's urc_port feature to apply inside
  usb_audio_off: {command: AT+QCFG="USBCFG", field: 7}   # keep the module's USB sound card off
  reboot: sync; reboot             # how "restart the module" is done inside; empty = the reboot feature
  files:                           # copied in with the capability, from the app's module kit
    - {kit: qdc507/prepare.sh, to: voice/prepare.sh, mode: "755"}
    - {kit: qdc507/qdc507_voice.ko, to: voice/qdc507_voice.ko, sha256: …}
  sound:                           # the call sound from inside the module
    prepare: sh {dir}/voice/prepare.sh {dir}/voice   # at every start; no sound unless it succeeds
    helper: ["{dir}/voice/modemist-voice", serve, --listen, "7290", …]   # restarted when it stops
    stream: tcp://127.0.0.1:7290   # the capability's --sound-stream
```

- `files`: `kit` names a file in the app's module kit (`app/resources/kit`,
  assembled by `module/make-kit.sh`; plain relative paths only), `to` is
  relative to `dir`. With `sha256` the app refuses a copy that differs. A
  file this build of the app does not carry is skipped (the install reports
  it); the sound's `prepare` then fails and the module simply has no call
  sound.
- `sound.helper` is the whole command line of `module/voice` `modemist-voice`
  (or another helper serving raw 8 kHz / 16-bit PCM on a local TCP port).
  Its options carry what differs per module: `--capture-device`,
  `--playback-device`, `--period`, `--vendor-lib`, `--route-device`,
  `--route-mixer NAME=ON:OFF` (repeat), `--stream-mixer NAME=ON:OFF`,
  `--reset-fifo` / `--reset-line` (after each call), `--no-pace` (when the
  driver blocks at the DSP's pace; QDC507's AFE proxy does not), `--rate`.
  See `module/README.md` and `profiles/dji/qdc507.yaml` (the one checked on a
  real module).
- `usb_audio_off`: for modules whose capability runs inside. It carries the
  call sound itself, so a sound card on USB is of no use and takes the
  speaker and microphone of whatever the module is plugged into (an iPad
  routes all its sound to it, with no way back to its own speaker; Android
  does the same). At every start inside the module the capability reads the
  USB composition with `command` (`<prefix>: "<name>",<VID>,<PID>,<0|1>,...`)
  and, when switch `field` (1-based after VID and PID) is on, writes it back
  with only that switch off. It changes at the module's next restart. Leave
  it out for modules whose capability cannot run inside: their USB sound card
  is how the app gets their call sound (`voice.audio: uac_at`), and its setup
  step turns the card on again when such a module is used from the app.

## Reading answers

Each query command has line rules. The first rule that matches a line
turns it into a record:

```yaml
lines:
  - prefix: "+QENG:"                      # line starts with this (case-insensitive); it is cut off
    when: {0: servingcell, 2: NR5G-SA}    # field index -> value ("a|b" = either)
    fields: [_, state, _, duplex, mcc:str, cell_id:hex, rsrp:int, sinr:int*2-20, bw_mhz=nr_bw]
    set: {rat: NR, role: serving}         # constants added to the record
    invalid: ["255"]                      # values that mean "not available"
```

- The rest of the line is split on commas (outside quotes); spaces and
  quotes around values are removed. `split:` changes the separator.
- No `prefix` but a `when`: the rule looks at bare data lines (Fibocom
  `AT+GTCCINFO?` prints those).
- `regex:` instead of `prefix`: capture groups become the fields.
- A query with `records:` and no `cmd` sends nothing and returns those
  records as they are; for facts the module cannot be asked about, e.g.
  `- records: [{kind: supported, rat: lte, bands: [1, 3, 8]}]`.

Field specs:

| Spec | Meaning |
|---|---|
| `_` | skip |
| `name` | a number if it looks like one, else text |
| `name:str` | text (keeps leading zeros, e.g. MNC `01`) |
| `name:int`, `name:hex`, `name:float` | numbers |
| `name:bands` | `1:3:8`, `(1,3,8)` or `(1-3,8)` → a list of numbers |
| `name=enum` | look the value up in `enums` |
| `name:int*0.5-23.5` | arithmetic after converting, left to right |
| `name:fibocom_band` | a built-in conversion (Go, see `internal/profile/builtins.go`) |

Values `-` and empty, plus the profile's and the rule's `invalid` list, leave
the field out.

## Parameters

| `type` | Accepts |
|---|---|
| `int` | integer; `values`, `min`, `max`; `from: usb_modes` takes the values from the table |
| `enum` | one of `values` |
| `string` | letters, digits and `: + . _ -` only |
| `text` | printable ASCII without `" \ ;` (`max` = length); for APN user names and passwords, inside quotes in the command |
| `list` | list of `item: int` or strings, joined with `join` (default `:`); `min` / `max` limit each number; `encode: fibocom_bands` turns `B3` / `n78` into Fibocom codes, `encode: lte_bitmask` turns `[1, 3]` into `0x5` |

Quotes, line breaks and `;` are never accepted, so a parameter cannot start
a second command. Every command also goes through the built-in safety rules
(IMEI changes are refused; USB modes without an AT port need confirmation).

## Tests

```yaml
profile: quectel-rm520n
cases:
  - name: serving cell, 5G SA
    feature: serving_cell
    answers:                      # command -> answer; last line is the final result
      AT+QENG="servingcell": |
        +QENG: "servingcell","NOCONN","NR5G-SA","TDD",460,01,9013B004,299,690E0F,633984,78,12,-107,-13,2,1,-
        OK
    records:                      # only the keys you list are compared
      - {rat: NR, band: 78, bw_mhz: 100, rsrp: -107}
    derived: {mode: SA}
    errors: 0                     # commands that answered ERROR
  - name: lock LTE bands
    feature: bands
    variant: lte
    params: {bands: [1, 3, 8]}
    commands: ['AT+QNWPREFCFG="lte_band",1:3:8']
  - name: slot 3 is refused
    feature: sim_slot
    params: {slot: 3}
    error: true
  - name: "wizard: auto dial off -> on"
    feature: auto_dial
    answers:
      AT+QMAP="MPDN_rule": |
        +QMAP: "MPDN_rule",0,0,0,0,0
        OK
    wizard: fix                   # ok, fix or unknown
    commands: ['AT+QMAP="MPDN_rule",0,1,0,0,1']   # what the fix sends
```

Every module profile in this directory must have a test file; `go test
./...` runs them all. Before sharing answers recorded from a real module,
remove IMEI, ICCID, IMSI, phone numbers, message text and cell IDs.
