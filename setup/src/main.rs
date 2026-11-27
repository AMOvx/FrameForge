#![windows_subsystem = "windows"]
//! FrameForge installer / uninstaller (single self-contained exe).
//!
//!   FrameForge_Setup.exe              install or update
//!   FrameForge_Setup.exe /uninstall   remove (Apps & Features calls this)

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use winreg::enums::*;
use winreg::RegKey;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const APP_EXE: &[u8] = include_bytes!("../../target/release/FrameForge.exe");
const WV2_DLL: &[u8] = include_bytes!("../../dist/WebView2Loader.dll");
const APP_ICO: &[u8] = include_bytes!("../../assets/icon.ico");

const APP_NAME: &str = "FrameForge";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXE_NAME: &str = "FrameForge.exe";
const UNINSTALLER: &str = "Uninstall FrameForge.exe";
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\FrameForge";
const WEBVIEW2_KEY: &str = r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";

// Previous name of this project (v2.x), migrated away on install.
const OLD_DIR: &str = r"C:\Program Files\AMOx\Razer Controller";
const OLD_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\AMOx_RazerController";

fn install_dir() -> PathBuf {
    PathBuf::from(std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into())).join(APP_NAME)
}

fn hidden(program: &str, args: &[&str]) -> bool {
    Command::new(program).args(args).creation_flags(CREATE_NO_WINDOW).output().map(|o| o.status.success()).unwrap_or(false)
}

fn ask(title: &str, text: &str) -> bool {
    rfd::MessageDialog::new().set_title(title).set_description(text).set_buttons(rfd::MessageButtons::YesNo).show()
        == rfd::MessageDialogResult::Yes
}

fn info(title: &str, text: &str, error: bool) {
    rfd::MessageDialog::new()
        .set_title(title)
        .set_description(text)
        .set_level(if error { rfd::MessageLevel::Error } else { rfd::MessageLevel::Info })
        .show();
}

fn main() {
    if std::env::args().any(|a| a.eq_ignore_ascii_case("/uninstall")) {
        uninstall();
        return;
    }

    let upgrading = install_dir().join(EXE_NAME).exists();
    let intro = format!(
        "FrameForge {VERSION} will be installed to:\n{}\n\n\
         • Start menu and desktop shortcuts\n\
         • Listed in Apps & Features with an uninstaller\n\
         • Nothing on your PC changes until you turn it on inside FrameForge\n\n\
         Continue?",
        install_dir().display()
    );
    if !ask(if upgrading { "Update FrameForge" } else { "Install FrameForge" }, &intro) {
        return;
    }

    if RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(WEBVIEW2_KEY).is_err() {
        let go = ask(
            "Microsoft WebView2 is required",
            "FrameForge's window is drawn with the Microsoft Edge WebView2 Runtime, which is not installed on this PC.\n\n\
             Open Microsoft's download page now? (Install the \"Evergreen Bootstrapper\", then run this setup again.)",
        );
        if go {
            let _ = Command::new("explorer.exe").arg("https://developer.microsoft.com/microsoft-edge/webview2/").spawn();
        }
        return;
    }

    // Close running copies (new and old name) before replacing files.
    hidden("taskkill.exe", &["/F", "/IM", EXE_NAME]);
    hidden("taskkill.exe", &["/F", "/IM", "RazerController.exe"]);
    std::thread::sleep(std::time::Duration::from_millis(600));

    if let Err(e) = install() {
        info("FrameForge setup", &format!("Installation failed:\n{e}"), true);
        return;
    }
    let migrated = remove_old_version();

    let mut done = format!("FrameForge {VERSION} is installed.");
    if migrated {
        done.push_str("\n\nThe old \"Razer Controller\" app was removed. FrameForge replaces it.");
    }
    done.push_str("\n\nStart FrameForge now?");
    if ask("FrameForge installed", &done) {
        let _ = Command::new(install_dir().join(EXE_NAME)).current_dir(install_dir()).spawn();
    }
}

fn install() -> Result<(), String> {
    let dir = install_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let exe = dir.join(EXE_NAME);
    fs::write(&exe, APP_EXE).map_err(|e| format!("Could not write {EXE_NAME}: {e}"))?;
    fs::write(dir.join("WebView2Loader.dll"), WV2_DLL).map_err(|e| format!("WebView2Loader.dll: {e}"))?;
    fs::write(dir.join("icon.ico"), APP_ICO).map_err(|e| format!("icon.ico: {e}"))?;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let uninst = dir.join(UNINSTALLER);
    if me != uninst {
        fs::copy(&me, &uninst).map_err(|e| format!("uninstaller: {e}"))?;
    }

    shortcuts(&exe, &dir, true);

    // If the user had "Start with Windows" on, point the task at the new location.
    if hidden("schtasks.exe", &["/Query", "/TN", APP_NAME]) {
        let tr = format!("\"{}\" --minimized", exe.display());
        hidden("schtasks.exe", &["/Create", "/F", "/TN", APP_NAME, "/SC", "ONLOGON", "/RL", "HIGHEST", "/DELAY", "0000:15", "/TR", &tr]);
    }

    let (key, _) = RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey(UNINSTALL_KEY).map_err(|e| format!("Registry: {e}"))?;
    let size_kb = (APP_EXE.len() + WV2_DLL.len() + APP_ICO.len()) as u32 / 1024 * 2;
    let _ = key.set_value("DisplayName", &APP_NAME);
    let _ = key.set_value("DisplayVersion", &VERSION);
    let _ = key.set_value("Publisher", &"AMOx");
    let _ = key.set_value("InstallLocation", &dir.to_string_lossy().to_string());
    let _ = key.set_value("DisplayIcon", &format!("{},0", exe.display()));
    let _ = key.set_value("UninstallString", &format!("\"{}\" /uninstall", uninst.display()));
    let _ = key.set_value("URLInfoAbout", &"https://github.com/AMOvx/FrameForge");
    let _ = key.set_value("EstimatedSize", &size_kb);
    let _ = key.set_value("NoModify", &1u32);
    let _ = key.set_value("NoRepair", &1u32);
    Ok(())
}

fn shortcuts(exe: &Path, dir: &Path, create: bool) {
    let ps = if create {
        format!(
            "$ws=New-Object -ComObject WScript.Shell; \
             foreach($p in @([Environment]::GetFolderPath('CommonDesktopDirectory'), [Environment]::GetFolderPath('CommonPrograms'))) {{ \
               $s=$ws.CreateShortcut((Join-Path $p 'FrameForge.lnk')); $s.TargetPath='{exe}'; $s.WorkingDirectory='{dir}'; \
               $s.IconLocation='{exe},0'; $s.Description='Gaming performance, debloat and fan control'; $s.Save() }}",
            exe = exe.display(),
            dir = dir.display()
        )
    } else {
        "foreach($p in @([Environment]::GetFolderPath('CommonDesktopDirectory'), [Environment]::GetFolderPath('CommonPrograms'))) { Remove-Item (Join-Path $p 'FrameForge.lnk') -Force -ErrorAction SilentlyContinue }".to_string()
    };
    hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &ps]);
}

/// Removes the v2 "Razer Controller" install. Returns true if one was found.
fn remove_old_version() -> bool {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let found = Path::new(OLD_DIR).exists() || hklm.open_subkey(OLD_KEY).is_ok();
    if !found {
        return false;
    }
    let _ = fs::remove_dir_all(OLD_DIR);
    let _ = fs::remove_dir(r"C:\Program Files\AMOx");
    let _ = hklm.delete_subkey_all(OLD_KEY);
    let ps = "Remove-Item \"$env:PUBLIC\\Desktop\\Razer Controller.lnk\",\"$env:USERPROFILE\\Desktop\\Razer Controller.lnk\" -Force -ErrorAction SilentlyContinue; \
              Remove-Item \"$env:ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\AMOx\" -Recurse -Force -ErrorAction SilentlyContinue";
    hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", ps]);
    true
}

fn uninstall() {
    let dir = install_dir();
    if !ask("Uninstall FrameForge", "Remove FrameForge from this PC?") {
        return;
    }
    let revert = ask(
        "Undo FrameForge's changes?",
        "Do you also want to undo every Windows tweak FrameForge applied and give the fans back to the laptop?\n\n\
         Choose No to keep your tweaks as they are.",
    );
    let exe = dir.join(EXE_NAME);
    hidden("taskkill.exe", &["/F", "/IM", EXE_NAME]);
    if revert && exe.exists() {
        let _ = Command::new(&exe).arg("--revert-all").status();
    }
    hidden("schtasks.exe", &["/Delete", "/F", "/TN", APP_NAME]);
    shortcuts(&exe, &dir, false);
    let _ = RegKey::predef(HKEY_LOCAL_MACHINE).delete_subkey_all(UNINSTALL_KEY);
    for f in [EXE_NAME, "WebView2Loader.dll", "icon.ico"] {
        let _ = fs::remove_file(dir.join(f));
    }
    // The uninstaller can't delete itself while running: remove the folder after we exit.
    let cmd = format!("ping 127.0.0.1 -n 3 >nul & rmdir /S /Q \"{}\"", dir.display());
    let _ = Command::new("cmd.exe").args(["/C", &cmd]).creation_flags(CREATE_NO_WINDOW).spawn();
    let data = std::env::var("LOCALAPPDATA").map(|l| format!("{l}\\FrameForge")).unwrap_or_default();
    info("FrameForge removed", &format!("FrameForge was uninstalled.\n\nYour settings and backups are kept in:\n{data}"), false);
}
