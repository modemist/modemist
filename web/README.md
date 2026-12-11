# The page

`index.html` is the whole web interface: one file, no outside resources
(the capability inside a module serves it to an iPad that may have no
internet). It is built into both programs with `include_str!`
(`crates/cap/src/api.rs`, `crates/host/src/router.rs`), so a change needs a
rebuild to show up there.

It talks only to the API in [`docs/cap-api-v1.md`](../docs/cap-api-v1.md).
`GET /api/v1/info` → `place` tells where it runs:

- `app`: the app's local server, several modules, the setup wizard and
  installing into a module;
- `module` / `host`: one capability, one module; no wizard. Inside a module
  the AT terminal needs pairing and calls need HTTPS (`/cert`).

Layout (macOS native, like CellDock): an icon rail (首页 / 短信 / 通话 /
模块 / 设置), a list column, and a detail pane. 首页 (the start page, Stitch
"起始页 · 状态概览") has no list column: one centred card with a one-line
state (clickable to the wizard when there are suggestions), four tiles for
the current module (module, network with the carrier's address, SIM card,
unread SMS and missed calls) and three shortcuts. Only on wide screens:
the phone layout (bottom tab bar) has no 首页 and opens on 模块. 模块 has four tabs (概览 / 网络 /
SIM 卡 / 高级); in the app the setup wizard is a sheet over the window. SMS
and calls switch modules with the pill at the bottom of their list. Narrow
screens get a bottom tab bar and show the list or the detail. Orange is the
only accent, in the design's two tones from #ec5800 (`--acc` #a23a00 for
buttons and switches, `--acc2` #cb4a00 for the rail, bubbles and badges);
status uses blue / amber / red with words. Light and dark follow the system
(设置 → 外观 overrides it). Icons are Material Symbols Outlined, inlined as
path data (Apache-2.0, see THIRD_PARTY_NOTICES.md). Calls: the dial pad,
the call card (with the DTMF keypad folded in) and one record on the right;
a call going on while something else is shown gets a bar at the top of the
detail pane. Designs: Stitch project "Modemist · CellDock 风格" (the call
screens and the icon sheet are in its copy "MIGRATED COPY of Modemist ·
CellDock 风格"); the app and menu bar icons are drawn by
`app/icons/src/make.py` after that sheet.

`#/tray` is the menu bar panel (Stitch "Modemist · 菜单栏弹窗"): the app
opens the page with it in a small borderless window under the menu bar
icon (`#/tray?fx=1` on macOS, where the window draws the popover material).
The panel asks the app for things by navigating to `/__app/size|open|hide|quit`;
the app catches those and cancels them (`dev.py` answers them 204, so the
panel can be tried in a browser). `MODEMIST_PANEL=1` makes the app open the
panel once, 3 s after start.

## Working on it

```bash
cargo run -p modemist-host --bin modemist -- serve --fake 3   # backend on :7280
python3 web/dev.py web/index.html 7280                        # page from disk on :7281
```

Open http://127.0.0.1:7281/ and reload after each edit. The fake module
rings with `AT+FAKERING="10086"` in the AT terminal, and receives a
message with `AT+FAKESMS="10086","text"`. `AT+FAKESIG=-105,-16,2` changes
its serving cell's RSRP, RSRQ and SINR (the overview should follow within
one poll), and `AT+FAKESLOW="AT+CGMR",3000` makes it slow to identify after
a restart, like a real module (`AT+CFUN=1,1` restarts it).
In a call, 保持 / 恢复 puts the call on hold and takes it back
(`POST {m}/calls/hold`, AT+CHLD=2 or the profile's `voice.hold`); the
call shows `held`, the timer runs on and the keypad is off meanwhile.

## Language

The page is written in Chinese and is Chinese unless 设置 → 通用 → 界面语言
says English or 跟随系统 (the system's first language; WebKit in the app
reports the app's language, so "follow the system" is not the default).
The choice is kept in `localStorage` (`modemist.lang`); in the app the page
also tells the shell (`POST /api/v1/app/prefs {"lang"}`), so the menu bar
menu and the notifications follow it.

The words are in `<script id="i18n" type="application/json">`, one entry
per line:

- `en` / `en_pat`: the page's Chinese → English. `tx()` translates every
  string `h()` puts on the page (text and `title` / `aria-label` /
  `placeholder`), so the code keeps writing Chinese. Patterns stand for
  strings with values: `"{0} 条未读": "{0} unread"`; values are translated
  too. Lists the page joins with ` · ` or `、` go part by part.
- `zh` / `zh_pat`: the backend's English → Chinese (setup wizard, risk
  rules, module profile docs, API errors). `bt()` wraps the places that
  show backend text; it tries the whole text, then sentence by sentence.
  In English the backend's own words are shown.
- Message text goes in through `raw()` / `ptn()` (text nodes), so a message
  that happens to read like a button is never translated.

After changing words in the page or in the backend messages, run

```bash
python3 web/i18n-check.py          # what is missing (exit 1 if anything)
python3 web/i18n-check.py --stub   # the missing entries as JSON to fill in
```

It reads the page's strings, the wizard's and the risk rules' English
(`crates/host/src/setup/check.rs`, `apply.rs`, `crates/at/src/guard.rs`) and
the `doc:` / `reason:` lines of the module profiles. Patterns for strings
the page builds with `+` show as "not used"; that is fine.

The app's own settings (`GET` / `POST /api/v1/app/prefs`: `lang`,
`autostart`) exist only in the app. 设置 → 通用 shows 登录时打开 (open at
login, macOS LaunchAgent / Windows Run key, started with `--at-login`: menu
bar / tray icon only, no window) when that answers.
