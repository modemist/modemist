# Modemist

用网页使用 USB 蜂窝模块（4G / 5G）：看信号和小区、收发短信、打电话、改模块设置。在 Mac、Windows、安卓上以 app 的形式运行；模块自己能跑程序的，Modemist 可以装进模块里，这时任何浏览器（比如 iPad）都能直接用这块模块。

[English](README.md)

![Mac app 里一块模块的状态：网络、信号、服务小区、四根天线、数据连接](screen_shoot/module-overview.png)

## 能做什么

- **状态**：信号、服务小区、运营商、注册状态、温度、数据连接。
- **短信**：收发。短信按 SIM 卡存档后从模块里删掉，模块存储不会满。
- **通话**：在浏览器里接打电话（WebRTC），能保持、按键，有通话记录。
- **设置**：频段、网络模式、USB 模式、APN、SIM 卡槽、射频开关等，具体看模块支持什么。有风险的改动会先确认。
- **插上就设置**：检查模块，按这台电脑需要的给出建议（比如 USB 模式），确认后再改。
- **AT 终端**：有风险的命令要先确认。
- 一台电脑可以同时接多块模块。
- 界面有中文和英文（设置 → 通用，默认中文）。app 可以设成登录电脑时打开，只在菜单栏 / 任务栏待命。

只要模块支持 3GPP 标准 AT 命令，基本功能就能用；模块特有的功能写在 YAML 档案里，见 [`profiles/README.md`](profiles/README.md)。

## 截图

<table>
<tr>
<td width="50%"><img src="screen_shoot/sms.png" alt="短信"></td>
<td width="50%"><img src="screen_shoot/setup-wizard.png" alt="设置向导"></td>
</tr>
<tr>
<td align="center">短信</td>
<td align="center">插上模块后的设置向导</td>
</tr>
<tr>
<td align="center"><img src="screen_shoot/phone-sms.png" alt="手机上的短信" width="260"></td>
<td align="center"><img src="screen_shoot/menu-bar-panel.png" alt="菜单栏弹窗" width="320"></td>
</tr>
<tr>
<td align="center">手机上</td>
<td align="center">菜单栏弹窗（macOS）</td>
</tr>
</table>

截图用的是假模块（`modemist serve --fake 3`），界面切成了英文。通话、AT 终端、网络设置、深色模式等更多截图在 [`screen_shoot/`](screen_shoot/)。

## 现状

### 模块

| 模块 | 芯片 | 档案 | 真机测过 |
|---|---|---|---|
| 大疆 QDC507（移远 EC25 同级，LTE） | 高通 | ✅ | ✅ 接 Mac 测过：状态、短信、设置、切 USB 模式、经模块上网、装进模块运行（开机自启）、通话双向都听得清 |
| 移远 RM520N-GL / RM530N-GL | 高通 | ✅ | 还没有 |
| 移远 RM500Q-GL / RM502Q | 高通 | ✅ | 还没有 |
| 移远 RM500U-CN / RM500U-CNV / RG500U / RG200U | 展锐 | ✅ | 还没有 |
| 广和通 FM150 / FG150 | 高通 | ✅ | 还没有 |
| 广和通 FM160 | 高通 | ✅ | 还没有 |
| 广和通 FM650 / FG650 | 展锐 | ✅ | 还没有 |
| 其他模块 | — | — | 只用标准 3GPP 命令 |

没试过的档案是照厂家 AT 手册写的，并用手册里的示例回复做了测试（`profiles/*/*.test.yaml`）。手上有这些模块的话，欢迎开 issue 说说哪些能用、哪些不行。

### 平台

| 在哪跑 | 现状 |
|---|---|
| macOS（Apple 芯片） | app 带菜单栏图标；真机测过，包括经模块 USB 声卡通话 |
| Windows 10 / 11 | 安装包能编出来。和 Mac 一样：经厂家驱动的 COM 口或 WinUSB 连 AT 口、找模块网卡、走 ADB（往模块里装、认出模块里已装）。缺驱动会列出来并给办法：Modemist 一键装 Windows 自带的 WinUSB 驱动（弹一次管理员确认），或者去厂家下载。只交叉编译过：还没在 Windows 上跑过，没接模块试过 |
| 安卓 | APK 能编出来，在模拟器上用假模块跑过；没接真模块试过 |
| 模块里（ARMv7 Linux） | `modemist-cap`，4.8 MB 静态程序；在模块里跑通，用 HTTPS 提供网页 |
| iPad / 任意浏览器 | 经模块的 USB 网卡连到装在模块里的 Modemist。Mac 浏览器上试过，iPad 还没试 |

### 已知限制

- 模块在 QMI 模式下电脑上没有网卡，连不到装在模块里的 Modemist。设置向导会建议切到 ECM。
- Windows 上模块的 ADB 接口没驱动（WinUSB）之前，app 认不出模块里已经装了 Modemist，电脑这边也会管它，两边都会读短信。缺驱动提示里可以直接装。
- 装进模块要档案里有 `install:` 段，目前只有 QDC507 有。装进去会改模块里哪些东西，见 [`module/README.md`](module/README.md)。

## 结构

两部分，用同一套接口（[`docs/cap-api-v1.md`](docs/cap-api-v1.md)）：

- **能力程序**（`crates/cap`）经 AT 口管一块模块，提供接口和网页。可以装在模块里单独跑（`modemist-cap`），也可以当库带在 app 里，一块模块一个。
- **app**（`crates/host` + `app/`，Tauri）找模块、跑设置向导、往允许的模块里装能力程序，并把每块模块的网页交给它的能力程序：模块里有就用模块里的，没有就用 app 自己的。

| 目录 | 内容 |
|---|---|
| `crates/` | Rust 工作区：AT 会话、解析、短信编解码、档案、存档、通话声音、HTTP、能力程序、app 逻辑、假模块 |
| `app/` | Tauri app（macOS、Windows、安卓） |
| `web/` | 网页（app 和能力程序用同一份） |
| `profiles/` | 模块档案（YAML）和测试 |
| `module/` | 能力程序以外、在模块里跑的东西（通话声音助手、QDC507 专用文件） |
| `tests/blackbox` | 接口 v1 黑盒测试，任何实现都能跑 |
| `third_party/` | 第三方部分，见 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) |
| `legacy/` | 早先的 Go 版，已冻结 |

## 编译

```bash
cargo test --workspace --exclude modemist-app
cargo run -p modemist-host --bin modemist -- serve --fake 3   # http://127.0.0.1:7280/，三块假模块
```

模块里的程序、app 和安装包怎么编，见 [`docs/build.md`](docs/build.md)。

## 许可

Modemist 按 GNU 通用公共许可证第 3 版（GPL-3.0-only）发布，见 [`LICENSE`](LICENSE)。

第三方部分各按自己的许可，见 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)。其中 MaVo 的两个 QDC507 内核模块以 GPL-2.0 二进制随附。
