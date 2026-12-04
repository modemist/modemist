# Files that run inside modules

The capability (`crates/cap`, `modemist-cap`) is the same for every module.
What differs per module is here, and each module profile says what of it to
copy and run (`install.files`, `install.sound`; see `profiles/README.md`).
`module/make-kit.sh` puts them into the app's module kit
(`app/resources/kit`), from which the app copies them.

| Path | For | What |
|---|---|---|
| `voice/` | any module whose call sound can be reached from inside | `modemist-voice`: serves the call sound as raw 8 kHz PCM on a local TCP port for `modemist-cap --sound-stream`. Generic: devices, mixers, the voice session, the after-call reset and the vendor library are options from the profile. Built per module C library (`voice/build.sh`: ARMv7 soft-float glibc 2.22, the QDC507's). |
| `qdc507/` | DJI QDC507 only | `prepare.sh` (loads MaVo's two kernel modules, sends the vendor's VoLTE calibration), `call-test.sh` (a check during a live call). |

The QDC507's kernel modules (`qdc507_aprv3.ko`, `qdc507_voice.ko`) come from
MaVo (built for that module's 3.18.44 kernel, GPL-2.0) and are kept
unchanged in `third_party/mavo/` (where they come from and what source
exists: `THIRD_PARTY_NOTICES.md`). `make-kit.sh` adds them to the kit with
the GPL text; `--mavo DIR` takes them from another directory.

A new module needs: how to reach its call sound inside (its PCMs, mixers,
whether a voice session must be opened, what to do after a call), which
files that takes and where they go, and a `modemist-voice` build for its C
library — all written in its profile, tried on the real module. Other open
projects worth reading first: MaVo (QDC507), SimHolder (QDC507, USB audio),
and for Quectel's standard firmware the `AT+QPCMV` path (MultiMedia1 with
`VOC_REC_DL` / `Incall_Music`, which `--stream-mixer` covers).
