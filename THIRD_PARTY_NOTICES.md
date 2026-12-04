# Third-party notices

What in this repository, and in the programs and module kit built from it,
comes from others. Modemist itself is licensed under GPL-3.0-only
([`LICENSE`](LICENSE)).
License texts are in [`third_party/licenses/`](third_party/licenses/).

## MaVo's QDC507 voice kernel modules (GPL-2.0, included as binaries)

| File | Bytes | SHA-256 |
|---|---:|---|
| `third_party/mavo/qdc507_aprv3.ko` | 36,664 | `3d82d3dec4f1e323201bba87156df9d41438e08314097353f2607f9117211d4a` |
| `third_party/mavo/qdc507_voice.ko` | 999,236 | `ed3821682d5309969a01c764192c83feff9669c61ef237c69475cd1619cf296c` |

- **What**: two loadable Linux kernel modules for the DJI QDC507 (Quectel
  EG25 class, kernel 3.18.44): APRv3, and the Q6 AFE audio stack with a
  sound card, which give the module the PCMs its call sound is read from.
- **From**: MaVo, <https://github.com/moluncn/mavo>, commit
  `0443dfdaf8aec086fd76ba2ee9152fd908114524` (release v0.1.2),
  `Resources/ModuleVoice/`. Built by MaVo's authors; copied here unchanged.
- **License**: GPL-2.0 (both declare `license=GPL v2`):
  [`third_party/licenses/GPL-2.0.txt`](third_party/licenses/GPL-2.0.txt).
- **Source**: MaVo states they are derived from
  `the-modem-distro/quectel_eg25_kernel`, commit
  `82ed00908b3e8efc3ff0de27d2b5a7c0524ecd7f`:
  <https://github.com/the-modem-distro/quectel_eg25_kernel/tree/82ed00908b3e8efc3ff0de27d2b5a7c0524ecd7f>.
  The drivers inside (APR, `sound/soc/msm/qdsp6v2/` — `q6afe.c`,
  `msm-dai-q6-v2.c`, `msm-pcm-afe-v2.c`, `msm-pcm-routing-v2.c` and others)
  are in that tree. What MaVo added to build them as loadable modules (an
  initcall bundler, the sound-card glue bound to the device-tree node, fixes
  to the exit paths) and their build inputs are not published by MaVo, and
  Modemist has no other source for these binaries. MaVo's build report is
  kept as [`third_party/mavo/MODULE-REPORT.md`](third_party/mavo/MODULE-REPORT.md)
  (it describes an earlier build of the same design; its hashes are not
  these). For the complete source, ask MaVo's authors.
- **How Modemist uses them**: `module/make-kit.sh` puts them, with the GPL
  text, into the app's module kit; the app copies them only into a DJI
  QDC507, as its profile says (`profiles/dji/qdc507.yaml`, `install.files`,
  pinned by SHA-256), and `module/qdc507/prepare.sh` loads them at each
  start of the capability. They are only loaded into the running kernel;
  the module's boot image and firmware are not changed.

## Code derived from MaVo (MIT)

- `module/voice/modemist_voice.c` (the `modemist-voice` program in the
  module kit): the vendor audio library calls, the mixer handling and the
  voice session come from MaVo's `module/mavo_pcm_bridge.c` at the commit
  above. MIT License, Copyright (c) 2026 MaVo contributors:
  [`third_party/licenses/MaVo-MIT.txt`](third_party/licenses/MaVo-MIT.txt).

## Material Symbols icons (Apache-2.0)

- **What**: the outline icons in the page (`web/index.html`, `ICONS`: rail,
  lists, calls, notices), as SVG path data, 24 px grid, weight 400.
- **From**: Google's Material Symbols Outlined,
  <https://fonts.google.com/icons>, downloaded 2026-12-04 from
  `fonts.gstatic.com/s/i/short-term/release/materialsymbolsoutlined/<name>/default/24px.svg`.
- **License**: Apache License 2.0:
  [`third_party/licenses/Apache-2.0.txt`](third_party/licenses/Apache-2.0.txt).
  The paths are copied unchanged.

The app icon and the menu bar icon (`app/icons/src/make.py`) are Modemist's
own drawings, after the project's Stitch design.

## Read for behavior, no code copied

- `the-modem-distro/quectel_eg25_kernel` (GPL-2.0), above: how the AFE
  proxy PCMs pace reads and writes.
- SimHolder (the same author's QDC507 gateway): the QDC507 call-sound
  sequence (VoLTE mixers, wall-clock pace, reset after a call) and keeping
  SMS by archiving and then deleting them from the module.
- 3GPP TS 27.007 / 27.005 and the module makers' AT command manuals (not
  included).

## Rust crates

`modemist-app` and `modemist-cap` are built from about 470 crates from
crates.io, used unchanged. Almost all are MIT and/or Apache-2.0; others are
BSD-2/3-Clause, ISC, Zlib, Unicode-3.0, 0BSD, CC0, BSL-1.0, Unlicense, and
MPL-2.0 for five crates of the Tauri stack (`cssparser`, `cssparser-macros`,
`dtoa-short`, `option-ext`, `selectors`; their source is on crates.io). None
is GPL or LGPL. Every crate, version and license:
[`third_party/RUST_CRATES.md`](third_party/RUST_CRATES.md), made by
`third_party/rust-crates.sh` from `Cargo.lock`.

`legacy/` (the frozen Go version) has its own `go.mod` dependencies and is
not shipped.

---

## 中文

- **随包带的 GPL-2.0 二进制**：`third_party/mavo/` 里大疆 QDC507 用的两个内核模块（`qdc507_aprv3.ko`、`qdc507_voice.ko`），原样取自 MaVo（moluncn/mavo，0443dfd，v0.1.2），MaVo 说明它们改自 the-modem-distro/quectel_eg25_kernel 82ed009。MaVo 没公开把它们编成可加载模块的那部分代码和构建输入，Modemist 也没有别的源码；要完整源码请向 MaVo 作者索取。app 只把它们装进 QDC507（档案按 SHA-256 核对），不改模块闪存。
- **改自 MaVo 的代码（MIT）**：`module/voice/modemist_voice.c` 里调厂家声音库、混音器、语音会话的部分来自 MaVo 的 `mavo_pcm_bridge.c`。
- **Rust 依赖**：约 470 个，绝大多数 MIT / Apache-2.0，Tauri 那组里有 5 个 MPL-2.0，没有 GPL / LGPL；完整清单 `third_party/RUST_CRATES.md`。
