# FrameForge

Gaming performance, debloat and laptop fan control for Windows 10/11, in one small native app (about 1.6 MB, Rust + WebView2).

- **RAM & CPU:** fewer background processes (svchost grouping, unneeded services to Manual), SysMain and indexer off, Game DVR off, standby-memory cleaner.
- **Debloat:** remove Xbox apps and Gaming Services, Edge (WebView2 is kept and checked), OneDrive, Copilot/Recall, Widgets and preinstalled junk apps.
- **Privacy:** telemetry, activity history, ads and suggestions.
- **Fan control (Razer Blade):** both fans, a draggable temperature curve, a thermal guard, Balanced/Gaming/Creator/Custom modes with CPU/GPU boost, and the keyboard backlight. Works without Synapse.
- **Enhancements:** a game profile that switches power plan, fans and Razer mode when a game starts, a Call of Duty config fixer with backups, the NVIDIA frame limiter, and power plans.

### Safe by design
- Nothing changes until you switch it on.
- Every change records the exact previous value and can be undone on its own. **Settings → Undo all** reverts everything.
- A System Restore point is created before the first tweak of each session.
- Nothing polls with PowerShell in the background. Telemetry uses native Win32/NVML calls, and FrameForge idles at about 0% CPU in the tray.

## Install
Download `FrameForge_Setup.exe` from Releases and run it. It needs the Microsoft Edge WebView2 Runtime, which is preinstalled on Windows 11. Uninstall from Apps & Features; you can choose whether to revert all tweaks.

## Build
Requires Rust (`x86_64-pc-windows-gnu`) and [llvm-mingw](https://github.com/mstorsjo/llvm-mingw) on `PATH` (for `windres` and the linker; see `.cargo/config.toml`).

```bash
cargo build --release
```

```bash
cd setup && cargo build --release
```

Tests (the app manifest requires admin, so skip it for the test binary):

```bash
FF_NO_MANIFEST=1 cargo test --release
```

Read-only hardware report: `FF_NO_MANIFEST=1 cargo test --release diag -- --ignored --nocapture`

## Credits
- Debloat and privacy tweaks adapted from [Chris Titus Tech's WinUtil](https://github.com/ChrisTitusTech/winutil) (MIT).
- Razer EC protocol from [razer-laptop-control](https://github.com/rnd-ash/razer-laptop-control) and [razer-ctl](https://github.com/tdakhran/razer-ctl).

FrameForge is not affiliated with Razer, Microsoft, NVIDIA or Activision.
