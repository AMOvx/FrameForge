<p align="center">
  <img src="assets/banner.svg" alt="FrameForge: more frames, less Windows" width="100%">
</p>

<p align="center">
  <a href="https://github.com/AMOvx/FrameForge/releases/latest"><img alt="Download" src="https://img.shields.io/github/v/release/AMOvx/FrameForge?label=download&color=ff7a2f&style=flat-square"></a>
  <img alt="Windows 10/11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-5aa9e6?style=flat-square">
  <img alt="Written in Rust" src="https://img.shields.io/badge/Rust-native-f2b33d?style=flat-square">
  <img alt="Size" src="https://img.shields.io/badge/size-~2%20MB-4cc38a?style=flat-square">
  <a href="LICENSE"><img alt="MIT licence" src="https://img.shields.io/badge/license-MIT-8b92a1?style=flat-square"></a>
</p>

<p align="center"><b>A small, native Windows app that strips out what slows your games down, and gives Razer Blade owners real fan control without Synapse.</b></p>

---

## Why FrameForge

Most "FPS boosters" toggle a few placebo registry keys and then run their own background scripts forever. FrameForge does the opposite:

- **It only changes what you switch on.** There are no hidden "optimizations" on first launch.
- **Every change is reversible.** Before touching a setting, FrameForge records its exact previous value. Undo restores *your* value, not a guessed Windows default.
- **It costs nothing in the background.** All readings use native Windows and NVIDIA APIs, and FrameForge never launches PowerShell in a loop. In the tray it checks a few sensors every 3 seconds and draws nothing.
- **It tells you the trade-off.** Each tweak says what it does and what stops working, with a risk level and a restart flag.

## What's inside

| Page | What it does |
|---|---|
| **RAM & CPU** | Group services into fewer `svchost.exe` processes, set unneeded services to Manual, turn off SysMain, the search indexer and background Store apps, disable Game DVR recording and mouse acceleration, and optionally turn off Memory Integrity (VBS). |
| **Debloat** | Remove Xbox apps, Game Bar and Gaming Services, OneDrive, Copilot and Recall, Widgets and preinstalled junk apps. Edge removal **refuses to run unless the WebView2 runtime is installed separately**, so apps that need it keep working. |
| **Privacy** | Turn off telemetry, activity history, location tracking, sponsored apps, Bing in Start search and Delivery Optimization uploads. |
| **Windows** | End task from the taskbar, the classic right-click menu, file extensions, hibernation, long paths, temp and Windows Update cleanup. |
| **Fan control** | *Razer Blade:* control **both** fans with a draggable temperature curve, a thermal guard and a CPU-load floor. Switch Balanced, Gaming, Creator and Custom modes with CPU/GPU boost, and set the keyboard backlight. |
| **Enhancements** | A **game profile** that switches power plan, fans and Razer mode the moment your game starts and restores them when it closes. Also a **Call of Duty config fixer** with backups, a standby-memory cleaner, the NVIDIA frame limiter and power plans. |

## Safety net

- A **System Restore point** is created before the first change of each session.
- **Settings → Undo all** reverts every registry value and service FrameForge touched.
- The uninstaller asks whether to revert everything and hand the fans back to the laptop.
- FrameForge never injects into or reads game memory. The Call of Duty fixer only edits the game's own settings file, while the game is closed, and keeps a backup.

## Install

1. Download **`FrameForge_Setup.exe`** from [Releases](https://github.com/AMOvx/FrameForge/releases/latest).
2. Run it. It installs to `Program Files`, adds Start menu and desktop shortcuts, and registers an uninstaller.
3. On first launch, choose whether FrameForge starts with Windows and what the close button does.

FrameForge needs the [Microsoft Edge WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/), which is preinstalled on Windows 11. It runs as administrator because services, HKLM policies and the laptop's fan controller require it.

> **SmartScreen warning?** Releases aren't code-signed yet. Click *More info → Run anyway*, or build it yourself from source.

## Razer Blade support

Fan control talks directly to the laptop's embedded controller over HID, using the protocol documented by the open-source Linux projects listed under Credits.

| Model | USB PID | Status |
|---|---|---|
| Blade 15 Advanced (Mid-2019) | `0x0245` | Tested: both fans, modes and keyboard backlight |
| Blade 15 2018–2021, Blade 14/16 2023 | various | Expected to work. Please open an issue with the result |

Synapse can stay installed. FrameForge only accepts controller replies to its own commands, so the two don't mix up each other's data. You can also set Synapse's services to Manual from the Fan control page to free about 700 MB of RAM.

## Build from source

You need Rust (`x86_64-pc-windows-gnu`) and [llvm-mingw](https://github.com/mstorsjo/llvm-mingw) on `PATH`. The linker wrapper in `build-support/` is picked up automatically.

```bash
cargo build --release
```

```bash
cd setup && cargo build --release
```

Run the tests (skipping the admin manifest for the test binary):

```bash
FF_NO_MANIFEST=1 cargo test --release
```

Print a read-only hardware report, which is useful for bug reports:

```bash
FF_NO_MANIFEST=1 cargo test --release diag -- --ignored --nocapture
```

## Credits

- Debloat and privacy tweaks are adapted from [Chris Titus Tech's WinUtil](https://github.com/ChrisTitusTech/winutil) (MIT).
- The Razer EC protocol comes from [razer-laptop-control](https://github.com/rnd-ash/razer-laptop-control) and [razer-ctl](https://github.com/tdakhran/razer-ctl).

FrameForge is an independent project and is not affiliated with Razer, Microsoft, NVIDIA or Activision.

## License

[MIT](LICENSE) © 2026 AMOx
