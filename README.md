# Modemist

Tools for USB cellular modules (4G / 5G): find the module, find its AT port,
and talk to it — without vendor drivers on macOS, Linux and Android.

> **Status: M0, early.** A command-line tool for bring-up and testing.
> Nothing has been tested on a real module yet; module data comes from vendor
> documents. A desktop / Android / web app is planned on top of it.

[中文说明在下面](#中文说明)

## What works now

- `modemist list` — lists USB cellular modules, their interfaces, and which
  interface is (or may be) the AT port. `--probe` sends `AT` to find out.
- `modemist at CMD ...` — sends commands and prints the answers.
- `modemist term` — an interactive AT terminal that also shows unsolicited
  lines (`+CMTI`, `RING`, …) and handles the SMS `> ` prompt.
- `fakemodem` — a fake module on a pseudo-terminal, for development without
  hardware.

## Build

macOS:

```bash
brew install libusb
go build ./cmd/modemist
```

Linux: install `libusb-1.0-0-dev` and `pkg-config`, then `go build ./cmd/modemist`.

Go 1.25 or newer. Windows is not supported yet.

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

Without hardware:

```bash
go run ./cmd/fakemodem          # prints a path such as /dev/ttys012
./modemist term --tty /dev/ttys012
```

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

## Modules in the built-in table

From vendor documents, **not tested on hardware**:

| VID:PID | Module | USB mode | AT interface |
|---|---|---|---|
| 2c7c:0801 | Quectel RM520N / RM530N / RG520N | any `usbnet` | 2 |
| 2c7c:0800 | Quectel RM500Q / RM502Q / RG500Q | any `usbnet` | 2 |
| 2c7c:0900 | Quectel RM500U / RG500U / RG200U | `usbnet` 1 / 3 / 5 | 4 |
| 2cb7:0104 | Fibocom FM150 / FG150 | GTUSBMODE 32 / 17 | 2 |
| 2cb7:0105 | Fibocom FM150 / FG150 | GTUSBMODE 33 / 18 | 2 |
| 2cb7:0108 – 010a | Fibocom FM150 / FG150 | GTUSBMODE 21 – 23 | 1 |
| 2cb7:0110 / 0111 | Fibocom FM150 / FG150 | GTUSBMODE 29 / 30 (MBIM) | 2 / 4 |
| 2cb7:0107 / 010f | Fibocom FM150 / FG150 | GTUSBMODE 20 / 28 | none |
| 2cb7:0a04 – 0a07 | Fibocom FM650 / FG650 | GTUSBMODE 34 – 41 | probed |

Other modules work through the probe as long as they answer standard AT
commands. Sources are listed in `internal/modem/known.go`.

## Contributing

Module support is meant to grow by contributions: a module profile plus a
recording of real command / response pairs that the parsers are tested
against. Before sharing a recording, remove IMEI, ICCID, IMSI, phone numbers,
SMS text and cell IDs. Vendor manuals are copyrighted; link to them instead
of adding them to the repository.

## License

Not chosen yet. Until a license file is added, all rights are reserved.

---

## 中文说明

Modemist：给 USB 蜂窝模块（4G / 5G）用的工具。插上就能找到模块和它的 AT 口，在 Mac、Linux、安卓上不用装驱动。

**现在是 M0，很早期**：只有命令行工具，用来上板调试、测试。**还没在真模块上测过**，模块资料都来自厂家文档。以后在这个基础上做桌面 / 安卓 / 网页 app。

- `modemist list --probe`：列出模块、各个接口，发 `AT` 找出 AT 口。
- `modemist at ATI 'AT+CSQ'`：发命令、打印回复。
- `modemist term`：交互式 AT 终端，能看到 `+CMTI`、`RING` 这类主动上报，发短信时会接住 `> ` 提示。
- `go run ./cmd/fakemodem`：在伪终端上假装一个模块，没有实物也能开发；再用 `modemist term --tty <它打印的路径>` 连上去。

编译：Mac 上先 `brew install libusb`，再 `go build ./cmd/modemist`。要 Go 1.25 以上，Windows 还不支持。

会让模块失联、断网或者磨 flash 的命令，`at` 不加 `--force` 不发，`term` 要你输入 `yes` 才发；改 IMEI 的命令一律不发。

许可还没定；加许可文件之前，保留所有权利。
