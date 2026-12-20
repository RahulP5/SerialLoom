<div align="center">

<img src="assets/logo.svg" width="112" alt="SerialLoom logo" />

# SerialLoom

**Weave serial ports together.**
Create virtual COM ports, split one port between many apps, join ports, bridge serial devices to the network and simulate a GPS, all in a live visual editor.

**[Website](https://www.serialloom.com/) · [Download](https://www.serialloom.com/download/)**

[![CI](https://github.com/RahulP5/SerialLoom/actions/workflows/ci.yml/badge.svg)](https://github.com/RahulP5/SerialLoom/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-6366f1.svg)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-22d3ee.svg)
![Built with](https://img.shields.io/badge/built%20with-Rust%20%2B%20Tauri-orange.svg)

<img src="docs/images/topology.png" alt="SerialLoom topology view in the light theme: a GPS feed split into three virtual ports, a virtual null-modem pair, and a PLC port bridged to TCP" />

</div>

## Why SerialLoom

Many tools, from navigation software to PLC programmers, talk to devices over serial (COM) ports. Usually only one program can open a port at a time, and two programs cannot talk to each other without a cable. SerialLoom fixes both:

- **Self-contained.** One installer. Virtual ports use Windows' own USB serial driver, so nothing else needs installing or test mode.
- **Visual.** Ports and connections appear as a live graph with throughput on every link.
- **Open source.** MIT licensed and written in Rust.

## Features

| | |
|---|---|
| **Virtual COM ports** | Create `COM20`, `COM21`, … that any Windows program can open. Baud rate, timeouts, DTR/RTS and `WaitCommEvent` work as on a real port, with a few [limitations](docs/USB_PORTS.md#limitations) (interval timeouts, CTS, break). |
| **Virtual null-modem pairs** | Two virtual ports wired together, so two programs can talk as if connected by a cable. Each program's DTR shows up at the other end as DSR and DCD. |
| **Split** | Share one physical port (e.g. a GPS on `COM3`) with several programs. Each gets its own virtual port. |
| **RTS and DTR to the device** | Choose which programs' RTS and DTR reach a physical port, for example to key a radio's PTT or reset a microcontroller through a split. A program's DTR can also drive the port's RTS, and each line can be inverted, for interfaces that need it ([#29](https://github.com/RahulP5/SerialLoom/issues/29)). Off until you turn it on in the connection's inspector. A program's RTS has a [limitation](docs/USB_PORTS.md#limitations). |
| **Join** | Merge several ports into one virtual port. |
| **Bridge** | Wire any two endpoints: COM ↔ COM, COM ↔ TCP server or client, COM ↔ UDP. |
| **Bus** | Every endpoint hears every other, like an RS-485 multidrop line. |
| **UDP** | Send and receive datagrams, as raw bytes or one NMEA 0183 sentence per datagram, the way many navigation and logging programs share data. Listens on this PC only unless you choose another address. |
| **GPS simulator** | Stand in for a GPS receiver: NMEA 0183 (RMC, GGA, GLL, GSA, GSV, VTG, ZDA, HDT) or NMEA 2000 in Actisense format, fixed or moving, with any fix quality, and changeable while it runs. Test navigation software without hardware. |
| **File replay** | Play raw bytes, NMEA 0183 sentences or Actisense NMEA 2000 records from a file into a connection, at a set rate or with the recorded timing, once or in a loop. |
| **Record to file** | Keep everything a connection carries in files for as long as it runs, for example a GPS's NMEA 0183 for a logbook next to the programs that use it live ([#28](https://github.com/RahulP5/SerialLoom/discussions/28)). One sentence per line, optionally with its UTC time, or raw bytes. Record what the device sends, or both directions with each line marked RX or TX and the port it came from, to log a program's conversation with a device. Files are named after the local date and time; a new one starts each day or hour, or at a size limit. File replay plays them back. |
| **Live topology** | Drag ports onto the canvas, watch data flow, inspect bytes in the traffic monitor (ASCII or hex). Right-click a link for an interactive trace window, or to record its traffic to a file, as raw bytes or one NMEA 0183 sentence per line. |
| **Any baud rate** | Programs pick any speed (300 to 12 Mbaud, standard or custom) and framing; the topology shows what each program chose. Virtual ports move data at full speed whatever the setting. Real ports use the speed you set for them. |
| **Persistent** | Connections are saved and can start automatically with SerialLoom. *Backup* exports them, with your virtual ports and layout, to a JSON file and imports them again. |
| **Automation** | Test scripts and tools can create virtual pairs, connect real devices (bridge or split), and start, stop or delete connections with `serialloom-cli` or a local API ([docs/AUTOMATION.md](docs/AUTOMATION.md)); the CLI starts SerialLoom in the background when needed. Off until you turn it on; only your own Windows account can use it. |
| **No repeated admin prompts** | The bundled SerialLoom Helper service creates, renumbers and removes SerialLoom's own ports without asking each time. |
| **Runs in the background** | Closing the window keeps SerialLoom in the notification area, so ports stay open. It can also start there when you sign in. *Quit SerialLoom* in the icon's menu closes every port. |
| **Light and dark themes** | Follows Windows, or choose one in *Settings*. |
| **Nine languages** | English, German, Spanish, French, Portuguese (Brazil), Russian, Simplified Chinese, Japanese and Korean. |

## Install

Download the latest installer from [serialloom.com](https://www.serialloom.com/download/) (also on [GitHub Releases](https://github.com/RahulP5/SerialLoom/releases)) and run it. The installer sets up everything virtual ports need, including the bundled virtual USB controller. The installer also registers SerialLoom Helper, a small service that creates, renumbers and removes SerialLoom's own virtual ports, so Windows does not ask for administrator permission each time. You can remove it in *Settings > Administrator permission*; Windows then asks for each change ([details](docs/AUTOMATION.md#serialloom-helper)).

Requirements: Windows 10 version 1803 or later, or Windows 11, x64.

To update, run the new installer: SerialLoom updates in place, and your virtual ports keep their COM numbers, with connections and settings kept.

SerialLoom shows a notice when a new version is out. To find out, it asks GitHub for the latest release when it starts and once a day; the request contains no personal data. Turn it off under *Settings > Updates*.

> Virtual COM ports work on any Windows 10/11 PC with no test mode. SerialLoom presents each port to Windows as a software USB serial device, served by Windows' own driver through a bundled, Microsoft-signed virtual USB controller ([usbip-win2](https://github.com/vadimgrn/usbip-win2), BSD-2-Clause). See [docs/USB_PORTS.md](docs/USB_PORTS.md). The installer itself is not code-signed yet, so Windows SmartScreen may ask you to confirm (*More info* > *Run anyway*).

## Quick start

1. **Split a port:** drag `COM3` from the port list onto the canvas, keep the two "New virtual port" outputs, and press *Create split*. Point each app at one of the new COM ports.
2. **Null-modem pair:** press *Virtual pair* in the toolbar. Open each of the two ports in a different program.
3. **Serial over the network:** choose *Bridge*, pick your serial port as side A and *TCP server* `0.0.0.0:7000` as side B.
4. **Simulate a GPS:** click *NMEA 0183 simulator* at the top of the Ports list, keep one output as a new virtual port such as `COM15`, and open that port in your navigation software. The scripts in [docs/examples/python](docs/examples/python) show what arrives.
5. **Log a GPS all day:** in the split from step 1, add a *Record to file* output and choose a folder. Each day's NMEA goes to its own file, such as `gps_2026-12-16_08-00-00.nmea`, while your programs use the virtual ports.
6. **From a script or test:** turn on *Settings > Automation*, then run `serialloom-cli pair COM41 COM42` to create a pair and `serialloom-cli delete COM41` to remove it again. [docs/AUTOMATION.md](docs/AUTOMATION.md) covers every command, connecting real hardware, test benches and CI, and the API for other languages.

## Build from source

```powershell
# Prerequisites: Rust (MSVC), Node.js 20+, and for the driver: WDK + LLVM 17 (see docs/DRIVER.md)
git clone https://github.com/RahulP5/SerialLoom.git
cd SerialLoom
npm install

.\scripts\fetch-usbip-win2.ps1                  # fetch the Microsoft-signed virtual USB controller
.\drivers\serialloom-port\package.ps1 -NoSign   # build SerialLoom's own (optional) driver package
npm run app:dev                                 # run the app in development mode
npm run app:build                               # build the installer
```

To work on the UI only, run `npm run dev` and open http://localhost:1420. In a plain browser the UI uses simulated data.

## Project layout

```
crates/serialloom-core        routing engine, driver management, persistence (no UI)
crates/serialloom-proto       contract shared by the driver and the app
crates/serialloom-port-logic  serial port behaviour used by the driver (unit tested)
crates/serialloom-cli         command-line control of the running app (serialloom-cli.exe)
drivers/serialloom-port       UMDF 2 virtual serial port driver (Rust)
src-tauri                     desktop shell and commands (Tauri 2)
src                           React + TypeScript UI (React Flow, Tailwind)
docs                          architecture, automation and driver guides
docs/examples/python          test scripts: virtual pairs, NMEA 0183, NMEA 2000, UDP
```

Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how the pieces fit together.

## Roadmap

- Run the routing engine as a Windows service, so connections also work before anyone signs in to Windows
- Pass a program's baud rate on to the real port, and modem lines over TCP (RFC 2217). A program's RTS and DTR already reach real serial ports (0.5.1).
- SerialLoom's own port driver ([docs/DRIVER.md](docs/DRIVER.md)) once Microsoft signs it. It handles the serial calls itself, without the [limitations](docs/USB_PORTS.md#limitations) of Windows' USB serial driver, such as a program's RTS reaching SerialLoom only with its DTR.
- Per-port settings in the UI

SerialLoom is for Windows only: Linux and macOS are not planned ([#27](https://github.com/RahulP5/SerialLoom/issues/27)).

## Feedback

SerialLoom is developed by [Rahul Pachpind](https://github.com/RahulP5). Bug reports and ideas are welcome in [Issues](https://github.com/RahulP5/SerialLoom/issues). To report a vulnerability, see [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © 2026 [Rahul Pachpind](https://github.com/RahulP5)
