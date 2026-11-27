//! Tweak engine: registry / service / script actions with real undo.
//!
//! Before any value is changed, its current state is recorded in
//! %LOCALAPPDATA%\FrameForge\tweak_state.json, so "Undo" restores exactly what
//! the machine had (not a guessed Windows default). Each tweak also carries a
//! documented default (`orig`) used only when no recording exists.
//!
//! Many entries are adapted from Chris Titus Tech's WinUtil (MIT licence),
//! https://github.com/ChrisTitusTech/winutil — credited in the README.

use crate::util;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Mutex;
use winreg::enums::*;
use winreg::{RegKey, RegValue};

// ------------------------------------------------------------- data model --

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum Hive {
    Hklm,
    Hkcu,
    HkuDefault,
}

#[derive(Clone, Debug)]
pub enum Val {
    Dword(u32),
    Sz(&'static str),
    Binary(&'static [u8]),
    /// Value must not exist.
    Delete,
    /// Installed RAM in KB, rounded up to a whole GB (svchost grouping).
    RamKb,
}

#[derive(Clone, Debug)]
pub enum Act {
    Reg { hive: Hive, path: &'static str, name: &'static str, val: Val, orig: Val },
    /// start: 2 Automatic, 3 Manual, 4 Disabled. Only changed while the
    /// service is still at `orig` (same safety rule as WinUtil).
    Svc { name: &'static str, start: u32, orig: u32 },
    Script { apply: &'static str, undo: Option<&'static str> },
}

#[derive(Clone, Debug)]
pub enum Detect {
    /// Compare registry values / service start types.
    Acts,
    /// Applied when none of these paths exist (env vars allowed).
    AllMissing(&'static [&'static str]),
    /// Applied when none of these AppX packages are installed.
    AppxMissing(&'static [&'static str]),
    /// One-shot action, no state.
    Action,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Safe,
    Moderate,
    Advanced,
}

#[derive(Clone, Debug)]
pub struct Tweak {
    pub id: &'static str,
    pub cat: &'static str,
    pub group: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
    pub warn: &'static str,
    pub risk: Risk,
    pub reboot: bool,
    pub acts: Vec<Act>,
    pub detect: Detect,
    pub recommended: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct TweakView {
    pub id: &'static str,
    pub cat: &'static str,
    pub group: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
    pub warn: &'static str,
    pub risk: Risk,
    pub reboot: bool,
    pub action: bool,
    pub status: &'static str,
    pub can_undo: bool,
    pub recommended: bool,
}

// ----------------------------------------------------------- saved state ----

#[derive(Serialize, Deserialize, Clone, Debug)]
enum Original {
    Reg { hive: Hive, path: String, name: String, vtype: Option<u32>, bytes: Vec<u8> },
    Svc { name: String, start: u32 },
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    applied: HashMap<String, Vec<Original>>,
}

fn state_path() -> std::path::PathBuf {
    util::data_dir().join("tweak_state.json")
}

fn load_state() -> State {
    fs::read_to_string(state_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_state(s: &State) {
    if let Ok(j) = serde_json::to_string_pretty(s) {
        let _ = fs::write(state_path(), j);
    }
}

static APPX_CACHE: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static ENGINE_LOCK: Mutex<()> = Mutex::new(());

// -------------------------------------------------------- registry helpers --

fn root(h: Hive) -> Option<RegKey> {
    match h {
        Hive::Hklm => Some(RegKey::predef(HKEY_LOCAL_MACHINE)),
        Hive::Hkcu => Some(RegKey::predef(HKEY_CURRENT_USER)),
        Hive::HkuDefault => RegKey::predef(HKEY_USERS).open_subkey_with_flags(".DEFAULT", KEY_ALL_ACCESS).ok(),
    }
}

fn regtype(n: u32) -> RegType {
    match n {
        1 => REG_SZ,
        2 => REG_EXPAND_SZ,
        3 => REG_BINARY,
        4 => REG_DWORD,
        7 => REG_MULTI_SZ,
        11 => REG_QWORD,
        _ => REG_NONE,
    }
}

fn ram_kb() -> u32 {
    let (total_gb, _, _) = crate::sysinfo::SysMonitor::memory();
    let gb = total_gb.ceil().max(1.0) as u64;
    (gb * 1024 * 1024).min(u32::MAX as u64) as u32
}

fn to_regvalue(v: &Val) -> Option<RegValue> {
    let sz = |s: &str| -> Vec<u8> { s.encode_utf16().chain(std::iter::once(0)).flat_map(|c| c.to_le_bytes()).collect() };
    Some(match v {
        Val::Dword(d) => RegValue { bytes: d.to_le_bytes().to_vec(), vtype: REG_DWORD },
        Val::Sz(s) => RegValue { bytes: sz(s), vtype: REG_SZ },
        Val::Binary(b) => RegValue { bytes: b.to_vec(), vtype: REG_BINARY },
        Val::RamKb => RegValue { bytes: ram_kb().to_le_bytes().to_vec(), vtype: REG_DWORD },
        Val::Delete => return None,
    })
}

fn reg_read(h: Hive, path: &str, name: &str) -> Option<RegValue> {
    root(h)?.open_subkey_with_flags(path, KEY_READ).ok()?.get_raw_value(name).ok()
}

fn reg_matches(h: Hive, path: &str, name: &str, want: &Val) -> bool {
    let cur = reg_read(h, path, name);
    match (want, cur) {
        (Val::Delete, None) => true,
        (Val::Delete, Some(_)) => false,
        (_, None) => false,
        (Val::RamKb, Some(c)) => {
            c.bytes.len() >= 4 && u32::from_le_bytes([c.bytes[0], c.bytes[1], c.bytes[2], c.bytes[3]]) >= ram_kb()
        }
        (w, Some(c)) => {
            let Some(w) = to_regvalue(w) else { return false };
            match w.vtype {
                REG_SZ => {
                    // Compare text, ignoring trailing NULs / type SZ vs EXPAND_SZ.
                    let a = String::from_utf16_lossy(&w.bytes.chunks(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect::<Vec<_>>());
                    let b = String::from_utf16_lossy(&c.bytes.chunks(2).map(|p| u16::from_le_bytes([p[0], *p.get(1).unwrap_or(&0)])).collect::<Vec<_>>());
                    a.trim_end_matches('\0') == b.trim_end_matches('\0')
                }
                _ => w.bytes == c.bytes,
            }
        }
    }
}

fn reg_write(h: Hive, path: &str, name: &str, v: Option<RegValue>) -> Result<(), String> {
    let r = root(h).ok_or("registry hive unavailable")?;
    match v {
        Some(val) => {
            let (k, _) = r.create_subkey(path).map_err(|e| format!("{path}: {e}"))?;
            k.set_raw_value(name, &val).map_err(|e| format!("{path}\\{name}: {e}"))
        }
        None => match r.open_subkey_with_flags(path, KEY_SET_VALUE) {
            Ok(k) => match k.delete_value(name) {
                Ok(_) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("{path}\\{name}: {e}")),
            },
            Err(_) => Ok(()),
        },
    }
}

// --------------------------------------------------------- service helpers --

fn svc_start(name: &str) -> Option<u32> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(format!(r"SYSTEM\CurrentControlSet\Services\{name}"))
        .ok()?
        .get_value::<u32, _>("Start")
        .ok()
}

fn svc_set(name: &str, start: u32) -> Result<(), String> {
    use windows_sys::Win32::System::Services::*;
    let n = util::wide(name);
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if !scm.is_null() {
            let h = OpenServiceW(scm, n.as_ptr(), SERVICE_CHANGE_CONFIG);
            if !h.is_null() {
                let ok = ChangeServiceConfigW(
                    h,
                    SERVICE_NO_CHANGE,
                    start,
                    SERVICE_NO_CHANGE,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                ) != 0;
                CloseServiceHandle(h);
                CloseServiceHandle(scm);
                if ok {
                    return Ok(());
                }
            } else {
                CloseServiceHandle(scm);
            }
        }
    }
    // Fallback: the registry value (takes effect after restart).
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(format!(r"SYSTEM\CurrentControlSet\Services\{name}"), KEY_SET_VALUE)
        .and_then(|k| k.set_value("Start", &start))
        .map_err(|e| format!("service {name}: {e}"))
}

// -------------------------------------------------------------- detection --

fn expand_env(p: &str) -> String {
    let mut out = String::new();
    let mut rest = p;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        if let Some(b) = after.find('%') {
            out.push_str(&std::env::var(&after[..b]).unwrap_or_default());
            rest = &after[b + 1..];
        } else {
            out.push_str(&rest[a..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

pub fn refresh_appx() {
    let r = util::run_powershell("Get-AppxPackage -AllUsers | Select-Object -ExpandProperty Name");
    let set: HashSet<String> = r.stdout.lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect();
    if let Ok(mut c) = APPX_CACHE.lock() {
        *c = Some(set);
    }
}

fn appx_installed(name: &str) -> Option<bool> {
    let c = APPX_CACHE.lock().ok()?;
    let set = c.as_ref()?;
    let n = name.to_lowercase();
    Some(if let Some(prefix) = n.strip_suffix('*') {
        set.iter().any(|p| p.starts_with(prefix))
    } else {
        set.contains(&n)
    })
}

fn status_of(t: &Tweak) -> &'static str {
    match &t.detect {
        Detect::Action => "action",
        Detect::AllMissing(paths) => {
            if paths.iter().all(|p| !std::path::Path::new(&expand_env(p)).exists()) { "applied" } else { "not_applied" }
        }
        Detect::AppxMissing(pkgs) => {
            let mut any_unknown = false;
            let mut present = 0;
            for p in pkgs.iter() {
                match appx_installed(p) {
                    Some(true) => present += 1,
                    Some(false) => {}
                    None => any_unknown = true,
                }
            }
            if any_unknown {
                "unknown"
            } else if present == 0 {
                "applied"
            } else {
                "not_applied"
            }
        }
        Detect::Acts => {
            let (mut total, mut hit, mut svc_total, mut svc_missing) = (0, 0, 0, 0);
            for a in &t.acts {
                match a {
                    Act::Reg { hive, path, name, val, .. } => {
                        total += 1;
                        if reg_matches(*hive, path, name, val) {
                            hit += 1;
                        }
                    }
                    Act::Svc { name, start, .. } => {
                        svc_total += 1;
                        match svc_start(name) {
                            None => svc_missing += 1,
                            Some(s) => {
                                total += 1;
                                // "Applied" also when the service is already at least as restricted.
                                if s >= *start {
                                    hit += 1;
                                }
                            }
                        }
                    }
                    Act::Script { .. } => {}
                }
            }
            if svc_total > 0 && svc_missing == svc_total && total == 0 {
                "na"
            } else if total == 0 {
                "unknown"
            } else if hit == total {
                "applied"
            } else if hit == 0 {
                "not_applied"
            } else {
                "partial"
            }
        }
    }
}

fn can_undo(t: &Tweak) -> bool {
    match t.detect {
        Detect::Action => false,
        Detect::AllMissing(_) | Detect::AppxMissing(_) => {
            t.acts.iter().any(|a| matches!(a, Act::Script { undo: Some(_), .. }))
        }
        Detect::Acts => true,
    }
}

pub fn list() -> Vec<TweakView> {
    catalog()
        .iter()
        .map(|t| TweakView {
            id: t.id,
            cat: t.cat,
            group: t.group,
            title: t.title,
            desc: t.desc,
            warn: t.warn,
            risk: t.risk,
            reboot: t.reboot,
            action: matches!(t.detect, Detect::Action),
            status: status_of(t),
            can_undo: can_undo(t),
            recommended: t.recommended,
        })
        .collect()
}

// ---------------------------------------------------------- apply / undo ----

pub fn apply(id: &str, log: &dyn Fn(String)) -> Result<(), String> {
    let _g = ENGINE_LOCK.lock();
    let cat = catalog();
    let t = cat.iter().find(|t| t.id == id).ok_or("unknown tweak")?;
    let mut state = load_state();
    let already_recorded = state.applied.contains_key(id);
    let mut originals = Vec::new();
    let mut errors = Vec::new();

    for a in &t.acts {
        match a {
            Act::Reg { hive, path, name, val, .. } => {
                if !already_recorded {
                    let cur = reg_read(*hive, path, name);
                    originals.push(Original::Reg {
                        hive: *hive,
                        path: path.to_string(),
                        name: name.to_string(),
                        vtype: cur.as_ref().map(|c| c.vtype.clone() as u32),
                        bytes: cur.map(|c| c.bytes).unwrap_or_default(),
                    });
                }
                if let Err(e) = reg_write(*hive, path, name, to_regvalue(val)) {
                    errors.push(e);
                }
            }
            Act::Svc { name, start, orig } => {
                let Some(cur) = svc_start(name) else { continue };
                if cur == *start {
                    continue;
                }
                if cur != *orig && !(cur < *start && *orig < *start) {
                    log(format!("  skipped {name}: start type was changed by something else"));
                    continue;
                }
                if !already_recorded {
                    originals.push(Original::Svc { name: name.to_string(), start: cur });
                }
                if let Err(e) = svc_set(name, *start) {
                    errors.push(e);
                }
            }
            Act::Script { apply, .. } => {
                let out = util::run_powershell(apply);
                for line in out.stdout.lines().filter(|l| !l.trim().is_empty()).take(12) {
                    log(format!("  {}", line.trim()));
                }
                if !out.ok {
                    let msg = out.stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("script failed").to_string();
                    errors.push(msg);
                }
            }
        }
    }

    if !already_recorded && !matches!(t.detect, Detect::Action) {
        state.applied.insert(id.to_string(), originals);
        save_state(&state);
    }
    util::log_file(&format!("apply {id}: {} error(s)", errors.len()));
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub fn undo(id: &str, log: &dyn Fn(String)) -> Result<(), String> {
    let _g = ENGINE_LOCK.lock();
    let cat = catalog();
    let t = cat.iter().find(|t| t.id == id).ok_or("unknown tweak")?;
    let mut state = load_state();
    let recorded = state.applied.remove(id);
    let mut errors = Vec::new();

    match &recorded {
        Some(origs) => {
            for o in origs.iter().rev() {
                match o {
                    Original::Reg { hive, path, name, vtype, bytes } => {
                        let v = vtype.map(|t| RegValue { bytes: bytes.clone(), vtype: regtype(t) });
                        if let Err(e) = reg_write(*hive, path, name, v) {
                            errors.push(e);
                        }
                    }
                    Original::Svc { name, start } => {
                        if let Err(e) = svc_set(name, *start) {
                            errors.push(e);
                        }
                    }
                }
            }
        }
        None => {
            // Not applied by FrameForge: fall back to the documented defaults.
            for a in t.acts.iter().rev() {
                match a {
                    Act::Reg { hive, path, name, orig, .. } => {
                        if let Err(e) = reg_write(*hive, path, name, to_regvalue(orig)) {
                            errors.push(e);
                        }
                    }
                    Act::Svc { name, start, orig } => {
                        if svc_start(name) == Some(*start) {
                            if let Err(e) = svc_set(name, *orig) {
                                errors.push(e);
                            }
                        }
                    }
                    Act::Script { .. } => {}
                }
            }
        }
    }
    for a in &t.acts {
        if let Act::Script { undo: Some(s), .. } = a {
            let out = util::run_powershell(s);
            for line in out.stdout.lines().filter(|l| !l.trim().is_empty()).take(12) {
                log(format!("  {}", line.trim()));
            }
            if !out.ok {
                errors.push(out.stderr.lines().next().unwrap_or("undo script failed").to_string());
            }
        }
    }
    save_state(&state);
    util::log_file(&format!("undo {id}: {} error(s)", errors.len()));
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

pub fn applied_ids() -> Vec<String> {
    load_state().applied.keys().cloned().collect()
}

pub fn create_restore_point() -> Result<(), String> {
    let out = util::run_powershell(
        r#"$k='HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\SystemRestore'
$old=(Get-ItemProperty -Path $k -Name SystemRestorePointCreationFrequency -ErrorAction SilentlyContinue).SystemRestorePointCreationFrequency
Set-ItemProperty -Path $k -Name SystemRestorePointCreationFrequency -Value 0 -Type DWord -Force
try { Enable-ComputerRestore -Drive "$env:SystemDrive\" -ErrorAction SilentlyContinue; Checkpoint-Computer -Description 'FrameForge - before tweaks' -RestorePointType MODIFY_SETTINGS -ErrorAction Stop; 'OK' }
catch { Write-Error $_ }
finally { if ($null -ne $old) { Set-ItemProperty -Path $k -Name SystemRestorePointCreationFrequency -Value $old -Type DWord -Force } else { Remove-ItemProperty -Path $k -Name SystemRestorePointCreationFrequency -ErrorAction SilentlyContinue } }"#,
    );
    if out.stdout.contains("OK") {
        Ok(())
    } else {
        Err(out.stderr.lines().next().unwrap_or("System Restore is unavailable").to_string())
    }
}

// ----------------------------------------------------------------- catalog --

use Act::{Reg, Script, Svc};
use Hive::{Hkcu, HkuDefault, Hklm};
use Val::{Delete, Dword, Sz};

fn reg(hive: Hive, path: &'static str, name: &'static str, val: Val, orig: Val) -> Act {
    Reg { hive, path, name, val, orig }
}

const XBOX_APPX: &[&str] = &[
    "Microsoft.GamingApp",
    "Microsoft.XboxApp",
    "Microsoft.XboxGamingOverlay",
    "Microsoft.XboxGameOverlay",
    "Microsoft.XboxSpeechToTextOverlay",
    "Microsoft.XboxIdentityProvider",
    "Microsoft.Xbox.TCUI",
    "Microsoft.GamingServices",
];

const BLOAT_APPX: &[&str] = &[
    "Clipchamp.Clipchamp",
    "Microsoft.BingNews",
    "Microsoft.BingWeather",
    "Microsoft.BingSearch",
    "Microsoft.GetHelp",
    "Microsoft.Getstarted",
    "Microsoft.MicrosoftSolitaireCollection",
    "Microsoft.MicrosoftOfficeHub",
    "Microsoft.People",
    "Microsoft.PowerAutomateDesktop",
    "Microsoft.Todos",
    "Microsoft.WindowsFeedbackHub",
    "Microsoft.WindowsMaps",
    "Microsoft.MixedReality.Portal",
    "Microsoft.SkypeApp",
    "Microsoft.ZuneVideo",
    "Microsoft.549981C3F5F10",
    "Microsoft.Windows.DevHome",
    "Microsoft.OutlookForWindows",
    "MicrosoftCorporationII.MicrosoftFamily",
    "MicrosoftTeams",
    "MSTeams",
];

const EDGE_REMOVE: &str = r#"
$wv = Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' -ErrorAction SilentlyContinue
if (-not $wv) { Write-Error 'WebView2 Runtime is not installed separately; refusing to remove Edge (FrameForge and many apps need WebView2).'; exit 1 }
$EdgeAppDir = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application"
$Path = $null
if (Test-Path -LiteralPath $EdgeAppDir) {
  $p = Join-Path $EdgeAppDir '*\Installer\setup.exe'
  if (Test-Path -Path $p) { $Path = Resolve-Path -Path $p | Select-Object -Last 1 }
}
if ($Path) {
  New-Item -Path "$env:SystemRoot\SystemApps\Microsoft.MicrosoftEdge_8wekyb3d8bbwe\MicrosoftEdge.exe" -Force | Out-Null
  Start-Process -FilePath $Path -ArgumentList '--uninstall --system-level --force-uninstall --delete-profile' -Wait
  Get-ChildItem "$env:PUBLIC\Desktop","$env:USERPROFILE\Desktop" -Filter 'Microsoft Edge*.lnk' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
  'Microsoft Edge removed.'
} else { 'Microsoft Edge is not installed.' }
if (-not (Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' -ErrorAction SilentlyContinue)) { Write-Error 'WARNING: WebView2 Runtime is missing after removal. Reinstall it from https://go.microsoft.com/fwlink/p/?LinkId=2124703' }
else { 'WebView2 Runtime kept.' }
"#;

const ONEDRIVE_REMOVE: &str = r#"
$OneDrivePath = $env:OneDrive
$Exists = -not [string]::IsNullOrWhiteSpace($OneDrivePath) -and (Test-Path -LiteralPath $OneDrivePath -PathType Container)
if ($Exists) { $Acl = Get-Acl -LiteralPath $OneDrivePath }
try {
  if ($Exists) { icacls $OneDrivePath /deny "*S-1-5-32-544:(D,DC)" | Out-Null }
  Get-Process OneDrive -ErrorAction SilentlyContinue | Stop-Process -Force
  $setup = Join-Path $env:SystemRoot 'System32\OneDriveSetup.exe'
  if (-not (Test-Path $setup)) { $setup = Join-Path $env:SystemRoot 'SysWOW64\OneDriveSetup.exe' }
  if (Test-Path $setup) { Start-Process -FilePath $setup -ArgumentList '/uninstall' -Wait }
  winget uninstall --id Microsoft.OneDrive --silent --accept-source-agreements 2>$null | Out-Null
  foreach ($p in @("$env:LocalAppData\Microsoft\OneDrive", "$env:ProgramData\Microsoft OneDrive")) {
    if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Recurse -Force -ErrorAction SilentlyContinue }
  }
} finally { if ($Exists) { Set-Acl -LiteralPath $OneDrivePath -AclObject $Acl } }
if ($Exists -and -not (Get-ChildItem -LiteralPath $OneDrivePath -Force)) { [IO.Directory]::Delete($OneDrivePath, $false); [Environment]::SetEnvironmentVariable('OneDrive', $null, 'User') }
if (Test-Path -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Services\OneSyncSvc') { Set-Service -Name OneSyncSvc -StartupType Disabled }
'OneDrive removed. Your files in the OneDrive folder were kept.'
"#;

const XBOX_REMOVE: &str = r#"
$pk = @('Microsoft.GamingApp','Microsoft.XboxApp','Microsoft.XboxGamingOverlay','Microsoft.XboxGameOverlay','Microsoft.XboxSpeechToTextOverlay','Microsoft.XboxIdentityProvider','Microsoft.Xbox.TCUI','Microsoft.GamingServices')
Get-Process -Name GameBar,GameBarFTServer,XboxPcApp,XboxPcAppFT,gamingservices,gamingservicesnet -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
foreach ($n in $pk) {
  Get-AppxPackage -AllUsers -Name $n | ForEach-Object { try { Remove-AppxPackage -Package $_.PackageFullName -AllUsers -ErrorAction Stop; "Removed $($_.Name)" } catch { "Could not remove $($_.Name): $($_.Exception.Message)" } }
  Get-AppxProvisionedPackage -Online | Where-Object DisplayName -eq $n | Remove-AppxProvisionedPackage -Online -ErrorAction SilentlyContinue | Out-Null
}
"#;

const XBOX_RESTORE: &str = r#"
winget install --id 9MWPM2CQNLHN --source msstore --accept-package-agreements --accept-source-agreements --silent
winget install --id 9MV0B5HZVK9Z --source msstore --accept-package-agreements --accept-source-agreements --silent
winget install --id 9NZKPSTSNW4P --source msstore --accept-package-agreements --accept-source-agreements --silent
'Gaming Services, Xbox app and Game Bar reinstalled from the Microsoft Store.'
"#;

const BLOAT_REMOVE: &str = r#"
$pk = @('Clipchamp.Clipchamp','Microsoft.BingNews','Microsoft.BingWeather','Microsoft.BingSearch','Microsoft.GetHelp','Microsoft.Getstarted','Microsoft.MicrosoftSolitaireCollection','Microsoft.MicrosoftOfficeHub','Microsoft.People','Microsoft.PowerAutomateDesktop','Microsoft.Todos','Microsoft.WindowsFeedbackHub','Microsoft.WindowsMaps','Microsoft.MixedReality.Portal','Microsoft.SkypeApp','Microsoft.ZuneVideo','Microsoft.549981C3F5F10','Microsoft.Windows.DevHome','Microsoft.OutlookForWindows','MicrosoftCorporationII.MicrosoftFamily','MicrosoftTeams','MSTeams')
foreach ($n in $pk) {
  Get-AppxPackage -AllUsers -Name $n | ForEach-Object { try { Remove-AppxPackage -Package $_.PackageFullName -AllUsers -ErrorAction Stop; "Removed $($_.Name)" } catch { "Skipped $($_.Name)" } }
  Get-AppxProvisionedPackage -Online | Where-Object DisplayName -eq $n | Remove-AppxProvisionedPackage -Online -ErrorAction SilentlyContinue | Out-Null
}
"#;

const WIDGETS_REMOVE: &str = r#"
Get-Process *Widget* -ErrorAction SilentlyContinue | Stop-Process -Force
Get-AppxPackage Microsoft.WidgetsPlatformRuntime -AllUsers | Remove-AppxPackage -AllUsers
Get-AppxPackage MicrosoftWindows.Client.WebExperience -AllUsers | Remove-AppxPackage -AllUsers
'Widgets removed.'
"#;

const AI_REMOVE: &str = r#"
Get-AppxPackage -AllUsers '*Copilot*' | Remove-AppxPackage -AllUsers -ErrorAction SilentlyContinue
winget uninstall -e --name 'Copilot' --silent --force --accept-source-agreements 2>$null | Out-Null
if (Get-Service -Name WSAIFabricSvc -ErrorAction SilentlyContinue) { Set-Service -Name WSAIFabricSvc -StartupType Disabled }
try { Disable-WindowsOptionalFeature -FeatureName Recall -Online -NoRestart -ErrorAction Stop | Out-Null; 'Recall disabled.' } catch { 'Recall is not present on this PC.' }
'Copilot removed.'
"#;

const RAZER_BLOCK: &str = r#"
$RazerPath = "$env:SystemRoot\Installer\Razer"
if (Test-Path $RazerPath) { Remove-Item "$RazerPath\*" -Recurse -Force -ErrorAction SilentlyContinue } else { New-Item -Path $RazerPath -ItemType Directory | Out-Null }
icacls $RazerPath /deny "*S-1-1-0:(W)" | Out-Null
'Razer auto-installer blocked.'
"#;

pub fn catalog() -> Vec<Tweak> {
    let mut v = Vec::new();
    let mut t = |id, cat, group, title, desc, warn, risk, reboot, recommended, acts, detect| {
        v.push(Tweak { id, cat, group, title, desc, warn, risk, reboot, recommended, acts, detect })
    };
    const ADV: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Advanced";

    // ===================================================== PERFORMANCE =====
    t("perf.svchost", "performance", "Fewer background processes",
      "Group Windows services into fewer svchost.exe processes",
      "By default Windows gives most services their own svchost.exe once you have more than 3.5 GB of RAM. Raising the split threshold to your RAM size groups them back together. This is the tweak that drops the process count from roughly 250+ to around 150 on a typical PC.",
      "If one grouped service crashes, it can take its group down with it. That's rare.",
      Risk::Moderate, true, true,
      vec![reg(Hklm, r"SYSTEM\CurrentControlSet\Control", "SvcHostSplitThresholdInKB", Val::RamKb, Dword(3_670_016))],
      Detect::Acts);

    t("perf.services_manual", "performance", "Fewer background processes",
      "Stop unneeded services from auto-starting",
      "Switches services nobody needs running all the time (Connected Devices, diagnostics, Maps, Edge/Google/Adobe updaters, link tracking, data usage) from Automatic to Manual. They still start on demand when something needs them.",
      "",
      Risk::Safe, true, true,
      ["CDPSvc", "DPS", "DusmSvc", "iphlpsvc", "MapsBroker", "PcaSvc", "StorSvc", "TrkWks", "edgeupdate", "gupdate", "AdobeARMservice", "WMPNetworkSvc"]
          .iter()
          .map(|n| Svc { name: n, start: 3, orig: 2 })
          .collect(),
      Detect::Acts);

    t("perf.sysmain", "performance", "CPU & disk activity",
      "Disable SysMain (Superfetch)",
      "SysMain pre-loads apps into RAM and causes background disk and CPU spikes. On an NVMe SSD the benefit is negligible, so turning it off removes random activity during games.",
      "Apps may open a little slower right after boot.",
      Risk::Moderate, false, true,
      vec![Svc { name: "SysMain", start: 4, orig: 2 }, Script { apply: "Stop-Service SysMain -Force -ErrorAction SilentlyContinue", undo: Some("Start-Service SysMain -ErrorAction SilentlyContinue") }],
      Detect::Acts);

    t("perf.search_index", "performance", "CPU & disk activity",
      "Disable Windows Search indexing",
      "Stops the indexer that re-scans your files in the background. Start-menu search still finds apps and settings.",
      "Searching file contents in Explorer becomes slower.",
      Risk::Moderate, false, false,
      vec![Svc { name: "WSearch", start: 4, orig: 2 }, Script { apply: "Stop-Service WSearch -Force -ErrorAction SilentlyContinue", undo: Some("Start-Service WSearch -ErrorAction SilentlyContinue") }],
      Detect::Acts);

    t("perf.background_apps", "performance", "CPU & disk activity",
      "Block Store apps from running in the background",
      "Stops Microsoft Store apps (Weather, Phone Link, News…) from waking up in the background.",
      "Store apps such as WhatsApp or Teams (Store version) only notify you while they are open.",
      Risk::Safe, false, true,
      vec![
          reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications", "GlobalUserDisabled", Dword(1), Dword(0)),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\AppPrivacy", "LetAppsRunInBackground", Dword(2), Delete),
      ],
      Detect::Acts);

    t("perf.edge_background", "performance", "RAM usage",
      "Stop Edge from preloading in the background",
      "Disables Edge Startup Boost and background mode, which keep several msedge.exe processes in RAM even when Edge is closed. WebView2 apps are not affected.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "StartupBoostEnabled", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "BackgroundModeEnabled", Dword(0), Delete),
      ],
      Detect::Acts);

    t("perf.game_dvr", "performance", "Gaming",
      "Turn off Xbox Game Bar background recording",
      "Game DVR keeps a video buffer recording while you play, which costs FPS and VRAM. This turns it off. Game Mode stays on.",
      "Win+Alt+R / \"record what happened\" stop working.",
      Risk::Safe, false, true,
      vec![
          reg(Hkcu, r"System\GameConfigStore", "GameDVR_Enabled", Dword(0), Dword(1)),
          reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\GameDVR", "AppCaptureEnabled", Dword(0), Dword(1)),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\GameDVR", "AllowGameDVR", Dword(0), Delete),
      ],
      Detect::Acts);

    t("perf.game_mode", "performance", "Gaming",
      "Keep Windows Game Mode on",
      "Game Mode gives the foreground game CPU priority and pauses Windows Update installs while you play.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hkcu, r"Software\Microsoft\GameBar", "AutoGameModeEnabled", Dword(1), Dword(0)),
          reg(Hkcu, r"Software\Microsoft\GameBar", "AllowAutoGameMode", Dword(1), Dword(0)),
      ],
      Detect::Acts);

    t("perf.hags", "performance", "Gaming",
      "Hardware-accelerated GPU scheduling",
      "Lets the GPU manage its own memory queue, which lowers latency on RTX cards and is required for DLSS Frame Generation.",
      "On a few older drivers this can cause stutter. Undo if you notice any.",
      Risk::Moderate, true, false,
      vec![reg(Hklm, r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers", "HwSchMode", Dword(2), Dword(1))],
      Detect::Acts);

    t("perf.mouse_accel", "performance", "Gaming",
      "Disable mouse acceleration",
      "Turns off \"Enhance pointer precision\" so the same hand movement always moves your aim the same distance.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hkcu, r"Control Panel\Mouse", "MouseSpeed", Sz("0"), Sz("1")),
          reg(Hkcu, r"Control Panel\Mouse", "MouseThreshold1", Sz("0"), Sz("6")),
          reg(Hkcu, r"Control Panel\Mouse", "MouseThreshold2", Sz("0"), Sz("10")),
      ],
      Detect::Acts);

    t("perf.visual_effects", "performance", "RAM usage",
      "Visual effects: best performance",
      "Turns off window animations, shadows, Aero Peek and live drag. Fonts stay smooth.",
      "Windows looks flatter and snappier.",
      Risk::Safe, false, false,
      vec![
          reg(Hkcu, r"Control Panel\Desktop", "DragFullWindows", Sz("0"), Sz("1")),
          reg(Hkcu, r"Control Panel\Desktop", "MenuShowDelay", Sz("200"), Sz("400")),
          reg(Hkcu, r"Control Panel\Desktop\WindowMetrics", "MinAnimate", Sz("0"), Sz("1")),
          reg(Hkcu, ADV, "ListviewAlphaSelect", Dword(0), Dword(1)),
          reg(Hkcu, ADV, "ListviewShadow", Dword(0), Dword(1)),
          reg(Hkcu, ADV, "TaskbarAnimations", Dword(0), Dword(1)),
          reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Explorer\VisualEffects", "VisualFXSetting", Dword(3), Dword(1)),
          reg(Hkcu, r"Software\Microsoft\Windows\DWM", "EnableAeroPeek", Dword(0), Dword(1)),
          reg(Hkcu, r"Control Panel\Desktop", "UserPreferencesMask", Val::Binary(&[144, 18, 3, 128, 16, 0, 0, 0]), Delete),
      ],
      Detect::Acts);

    t("perf.startup_delay", "performance", "Fewer background processes",
      "Remove the startup-apps delay",
      "Windows waits about 10 seconds before launching startup apps. This removes the wait so the desktop is ready sooner.",
      "",
      Risk::Safe, false, false,
      vec![reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Explorer\Serialize", "StartupDelayInMSec", Dword(0), Delete)],
      Detect::Acts);

    t("perf.vbs", "performance", "Gaming",
      "Turn off Memory Integrity (VBS / HVCI)",
      "Virtualization-based security can cost 5–15% FPS in CPU-limited games, which matters most on older CPUs such as 8th–10th-gen Intel.",
      "Lowers protection against kernel-level malware. Some anti-cheats (Vanguard, FACEIT) require it ON. Undo if a game refuses to start.",
      Risk::Advanced, true, false,
      vec![
          reg(Hklm, r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity", "Enabled", Dword(0), Dword(1)),
          reg(Hklm, r"SYSTEM\CurrentControlSet\Control\DeviceGuard", "EnableVirtualizationBasedSecurity", Dword(0), Delete),
      ],
      Detect::Acts);

    // ========================================================= PRIVACY =====
    t("priv.telemetry", "privacy", "Telemetry",
      "Disable telemetry and data collection",
      "Turns off Windows diagnostic data, the advertising ID, tailored experiences, inking/typing collection and feedback prompts. Also stops the DiagTrack and Error Reporting services.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\AdvertisingInfo", "Enabled", Dword(0), Delete),
          reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Privacy", "TailoredExperiencesWithDiagnosticDataEnabled", Dword(0), Delete),
          reg(Hkcu, r"Software\Microsoft\Speech_OneCore\Settings\OnlineSpeechPrivacy", "HasAccepted", Dword(0), Delete),
          reg(Hkcu, r"Software\Microsoft\Input\TIPC", "Enabled", Dword(0), Delete),
          reg(Hkcu, r"Software\Microsoft\InputPersonalization", "RestrictImplicitInkCollection", Dword(1), Delete),
          reg(Hkcu, r"Software\Microsoft\InputPersonalization", "RestrictImplicitTextCollection", Dword(1), Delete),
          reg(Hkcu, r"Software\Microsoft\InputPersonalization\TrainedDataStore", "HarvestContacts", Dword(0), Delete),
          reg(Hkcu, r"Software\Microsoft\Personalization\Settings", "AcceptedPrivacyPolicy", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\DataCollection", "AllowTelemetry", Dword(0), Delete),
          reg(Hkcu, ADV, "Start_TrackProgs", Dword(0), Delete),
          reg(Hkcu, r"Software\Microsoft\Siuf\Rules", "NumberOfSIUFInPeriod", Dword(0), Delete),
          Svc { name: "DiagTrack", start: 4, orig: 2 },
          Svc { name: "WerSvc", start: 4, orig: 3 },
      ],
      Detect::Acts);

    t("priv.activity", "privacy", "Telemetry",
      "Disable activity history",
      "Stops Windows from recording which apps and files you open and uploading that history. Clipboard history is not affected.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\System", "EnableActivityFeed", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\System", "PublishUserActivities", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\System", "UploadUserActivities", Dword(0), Delete),
      ],
      Detect::Acts);

    t("priv.location", "privacy", "Telemetry",
      "Disable location tracking",
      "Turns off the Windows location service and map auto-updates.",
      "Weather and Maps can't detect where you are.",
      Risk::Safe, false, false,
      vec![
          reg(Hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\location", "Value", Sz("Deny"), Sz("Allow")),
          reg(Hklm, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Sensor\Overrides\{BFA794E4-F964-4FDB-90F6-51056BFE4B44}", "SensorPermissionState", Dword(0), Dword(1)),
          reg(Hklm, r"SYSTEM\Maps", "AutoUpdateEnabled", Dword(0), Dword(1)),
          Svc { name: "lfsvc", start: 4, orig: 3 },
      ],
      Detect::Acts);

    t("priv.consumer", "privacy", "Ads & suggestions",
      "Stop Windows auto-installing sponsored apps",
      "Prevents Candy Crush-style \"suggested\" apps from appearing in the Start menu after updates.",
      "",
      Risk::Safe, false, true,
      vec![reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\CloudContent", "DisableWindowsConsumerFeatures", Dword(1), Delete)],
      Detect::Acts);

    t("priv.bing", "privacy", "Ads & suggestions",
      "Remove Bing web results from Start search",
      "Start-menu search only shows your apps, files and settings, not web results.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Search", "BingSearchEnabled", Dword(0), Delete),
          reg(Hkcu, r"Software\Policies\Microsoft\Windows\Explorer", "DisableSearchBoxSuggestions", Dword(1), Delete),
      ],
      Detect::Acts);

    t("priv.delivery", "privacy", "Network",
      "Disable Delivery Optimization uploads",
      "Stops your PC from uploading Windows updates to other PCs over the internet, which can eat bandwidth while you play.",
      "",
      Risk::Safe, false, true,
      vec![reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\DeliveryOptimization", "DODownloadMode", Dword(0), Delete)],
      Detect::Acts);

    t("priv.wpbt", "privacy", "Ads & suggestions",
      "Block firmware-injected software (WPBT)",
      "Stops PC firmware from silently installing OEM software into Windows at every boot.",
      "",
      Risk::Safe, true, false,
      vec![reg(Hklm, r"SYSTEM\CurrentControlSet\Control\Session Manager", "DisableWpbtExecution", Dword(1), Delete)],
      Detect::Acts);

    t("priv.device_metadata", "privacy", "Ads & suggestions",
      "Stop automatic companion-app downloads",
      "Stops Windows downloading manufacturer apps and icons when you plug in a device.",
      "",
      Risk::Safe, false, false,
      vec![reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\Device Metadata", "PreventDeviceMetadataFromNetwork", Dword(1), Delete)],
      Detect::Acts);

    // ========================================================= DEBLOAT =====
    t("debloat.xbox", "debloat", "Xbox & gaming",
      "Remove Xbox apps, Game Bar and Gaming Services",
      "Uninstalls the Xbox app, Game Bar, Gaming Services, Xbox Identity Provider and their overlays. That's roughly 6–10 background processes and 300–500 MB of RAM. Steam, Battle.net and Epic games (including Call of Duty on Steam) keep working.",
      "Game Pass and Microsoft Store games and Xbox sign-in in PC games (Minecraft Launcher, Forza, Sea of Thieves) stop working. Xbox controllers keep working. Undo reinstalls the apps from the Microsoft Store.",
      Risk::Advanced, false, false,
      vec![
          Script { apply: XBOX_REMOVE, undo: Some(XBOX_RESTORE) },
          reg(Hkcu, r"System\GameConfigStore", "GameDVR_Enabled", Dword(0), Dword(1)),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\GameDVR", "AllowGameDVR", Dword(0), Delete),
          Svc { name: "XblAuthManager", start: 4, orig: 3 },
          Svc { name: "XblGameSave", start: 4, orig: 3 },
          Svc { name: "XboxNetApiSvc", start: 4, orig: 3 },
      ],
      Detect::AppxMissing(XBOX_APPX));

    t("debloat.edge", "debloat", "Microsoft apps",
      "Remove Microsoft Edge (keeps WebView2)",
      "Uninstalls the Edge browser the same way WinUtil does. FrameForge checks that the separate WebView2 Runtime is installed first and refuses to run otherwise, so WebView2 apps (including FrameForge) keep working.",
      "Deletes Edge's profile (favourites, passwords). Export them first if you use Edge. Undo reinstalls Edge with winget.",
      Risk::Advanced, false, false,
      vec![Script { apply: EDGE_REMOVE, undo: Some("winget install --id Microsoft.Edge --source winget --accept-package-agreements --accept-source-agreements --silent") }],
      Detect::AllMissing(&[r"%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe"]));

    t("debloat.edge_policies", "debloat", "Microsoft apps",
      "Debloat Microsoft Edge",
      "If you keep Edge: turns off shopping assistant, rewards, collections, first-run nags, recommendations and Edge telemetry.",
      "",
      Risk::Safe, false, true,
      vec![
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\EdgeUpdate", "CreateDesktopShortcutDefault", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "PersonalizationReportingEnabled", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "ShowRecommendationsEnabled", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "HideFirstRunExperience", Dword(1), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "UserFeedbackAllowed", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "EdgeCollectionsEnabled", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "EdgeShoppingAssistantEnabled", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "ShowMicrosoftRewards", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "DiagnosticData", Dword(0), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Edge", "DefaultBrowserSettingsCampaignEnabled", Dword(0), Delete),
      ],
      Detect::Acts);

    t("debloat.onedrive", "debloat", "Microsoft apps",
      "Remove OneDrive",
      "Uninstalls OneDrive and stops it syncing in the background. Files already in your OneDrive folder stay on this PC (WinUtil's folder-protection step is kept).",
      "Files that only existed in the cloud are not downloaded. Make sure everything you need is on this PC first.",
      Risk::Advanced, false, false,
      vec![Script { apply: ONEDRIVE_REMOVE, undo: Some("winget install --id Microsoft.OneDrive --source winget --accept-package-agreements --accept-source-agreements --silent") }],
      Detect::AllMissing(&[r"%LOCALAPPDATA%\Microsoft\OneDrive\OneDrive.exe", r"%ProgramFiles%\Microsoft OneDrive\OneDrive.exe"]));

    t("debloat.ai", "debloat", "Microsoft apps",
      "Remove Copilot and disable Recall",
      "Uninstalls the Copilot app, turns off Windows AI features in Settings and Notepad, and disables Recall snapshots.",
      "",
      Risk::Moderate, true, true,
      vec![
          Script { apply: AI_REMOVE, undo: None },
          reg(Hkcu, r"Software\Policies\Microsoft\Windows\WindowsCopilot", "TurnOffWindowsCopilot", Dword(1), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\WindowsCopilot", "TurnOffWindowsCopilot", Dword(1), Delete),
          reg(Hklm, r"SOFTWARE\Policies\Microsoft\Windows\WindowsAI", "DisableAIDataAnalysis", Dword(1), Delete),
          reg(Hklm, r"SOFTWARE\Policies\WindowsNotepad", "DisableAIFeatures", Dword(1), Delete),
      ],
      Detect::Acts);

    t("debloat.widgets", "debloat", "Microsoft apps",
      "Remove Widgets",
      "Removes the Widgets board and its background web process (often 100–200 MB of RAM).",
      "Undo reinstalls it from the Microsoft Store.",
      Risk::Moderate, false, true,
      vec![Script { apply: WIDGETS_REMOVE, undo: Some("winget install --id 9MSSGKG348SP --source msstore --accept-package-agreements --accept-source-agreements --silent") }],
      Detect::AppxMissing(&["MicrosoftWindows.Client.WebExperience"]));

    t("debloat.apps", "debloat", "Preinstalled apps",
      "Remove preinstalled junk apps",
      "Removes Clipchamp, News, Weather, Get Help, Tips, Solitaire, Office Hub, People, Power Automate, To Do, Feedback Hub, Maps, Skype, Movies & TV, Cortana, Dev Home, new Outlook, Family and Teams (personal). Calculator, Photos, Notepad, Store, Terminal and Snipping Tool are kept.",
      "No one-click undo: reinstall any of these from the Microsoft Store if you miss one.",
      Risk::Moderate, false, true,
      vec![Script { apply: BLOAT_REMOVE, undo: None }],
      Detect::AppxMissing(BLOAT_APPX));

    t("debloat.razer_block", "debloat", "OEM software",
      "Block Razer Synapse auto-install",
      "Stops Windows from silently installing Razer Synapse (and driver co-installers) whenever a Razer device is detected. FrameForge's Fan Control replaces Synapse for fans and performance modes on Blade laptops.",
      "",
      Risk::Safe, false, false,
      vec![
          Script { apply: RAZER_BLOCK, undo: Some(r#"icacls "$env:SystemRoot\Installer\Razer" /remove:d *S-1-1-0 | Out-Null; 'Unblocked.'"#) },
          reg(Hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Device Installer", "DisableCoInstallers", Dword(1), Dword(0)),
      ],
      Detect::Acts);

    t("razer.services", "razer", "Synapse",
      "Stop Razer Synapse and Cortex from auto-starting",
      "Sets Razer's background services (Synapse, Central, Cortex game manager, Chroma SDK, Elevation) to Manual. On a Blade that's usually 10+ processes and 700–900 MB of RAM. FrameForge handles fans and performance modes without them.",
      "Keyboard lighting effects and macros made in Synapse won't load until you open Synapse yourself.",
      Risk::Moderate, true, false,
      ["RzSDKService", "RzSDKServer", "RazerCentralService", "Razer Synapse Service", "CortexLauncherService", "GameManagerService3", "RazerExperienceService", "razer_elevation_service", "Razer Game Manager Service 3"]
          .iter()
          .map(|n| Svc { name: n, start: 3, orig: 2 })
          .collect(),
      Detect::Acts);

    // ========================================================== SYSTEM =====
    t("sys.end_task", "system", "Taskbar & Explorer",
      "Add \"End task\" to the taskbar right-click menu",
      "Kill a frozen game straight from its taskbar icon.",
      "", Risk::Safe, false, true,
      vec![reg(Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarDeveloperSettings", "TaskbarEndTask", Dword(1), Delete)],
      Detect::Acts);

    t("sys.file_ext", "system", "Taskbar & Explorer",
      "Show file extensions",
      "Shows .exe, .txt and other extensions, so a fake \"photo.jpg.exe\" is easy to spot.",
      "", Risk::Safe, false, true,
      vec![reg(Hkcu, ADV, "HideFileExt", Dword(0), Dword(1))],
      Detect::Acts);

    t("sys.classic_menu", "system", "Taskbar & Explorer",
      "Classic right-click menu",
      "Brings back the full Windows 10 context menu without having to click \"Show more options\". Explorer restarts.",
      "", Risk::Safe, false, false,
      vec![
          reg(Hkcu, r"Software\Classes\CLSID\{86ca1aa0-34aa-4e8b-a509-50c905bae2a2}\InprocServer32", "", Sz(""), Delete),
          Script {
              apply: "Stop-Process -Name explorer -Force",
              undo: Some(r"Remove-Item 'HKCU:\Software\Classes\CLSID\{86ca1aa0-34aa-4e8b-a509-50c905bae2a2}' -Recurse -Force -ErrorAction SilentlyContinue; Stop-Process -Name explorer -Force"),
          },
      ],
      Detect::Acts);

    t("sys.hibernation", "system", "Power & storage",
      "Disable hibernation",
      "Deletes hiberfil.sys, which frees disk space equal to about 40% of your RAM. Sleep still works.",
      "Fast Startup and the Hibernate option are turned off.",
      Risk::Safe, false, false,
      vec![
          reg(Hklm, r"System\CurrentControlSet\Control\Session Manager\Power", "HibernateEnabled", Dword(0), Dword(1)),
          Script { apply: "powercfg.exe /hibernate off", undo: Some("powercfg.exe /hibernate on") },
      ],
      Detect::Acts);

    t("sys.long_paths", "system", "Power & storage",
      "Enable long file paths",
      "Allows paths longer than 260 characters, which avoids errors with deep mod folders and dev tools.",
      "", Risk::Safe, false, false,
      vec![reg(Hklm, r"SYSTEM\CurrentControlSet\Control\FileSystem", "LongPathsEnabled", Dword(1), Dword(0))],
      Detect::Acts);

    t("sys.verbose_bsod", "system", "Troubleshooting",
      "Detailed blue-screen information",
      "Shows the technical stop code details instead of a sad face, which makes crashes easier to diagnose.",
      "", Risk::Safe, false, false,
      vec![
          reg(Hklm, r"SYSTEM\CurrentControlSet\Control\CrashControl", "DisplayParameters", Dword(1), Dword(0)),
          reg(Hklm, r"SYSTEM\CurrentControlSet\Control\CrashControl", "DisableEmoticon", Dword(1), Dword(0)),
      ],
      Detect::Acts);

    t("sys.numlock", "system", "Troubleshooting",
      "Num Lock on at startup",
      "", "", Risk::Safe, false, false,
      vec![
          reg(HkuDefault, r"Control Panel\Keyboard", "InitialKeyboardIndicators", Sz("2"), Sz("0")),
          reg(Hkcu, r"Control Panel\Keyboard", "InitialKeyboardIndicators", Sz("2"), Sz("0")),
      ],
      Detect::Acts);

    t("sys.temp_clean", "system", "Cleanup",
      "Delete temporary files",
      "Empties your user and Windows Temp folders. Files that are in use are skipped.",
      "", Risk::Safe, false, false,
      vec![Script {
          apply: r#"$b=(Get-ChildItem $env:TEMP,"$env:SystemRoot\Temp" -Recurse -Force -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum; Remove-Item "$env:TEMP\*","$env:SystemRoot\Temp\*" -Recurse -Force -ErrorAction SilentlyContinue; $a=(Get-ChildItem $env:TEMP,"$env:SystemRoot\Temp" -Recurse -Force -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum; "Freed {0:N0} MB" -f (($b-$a)/1MB)"#,
          undo: None,
      }],
      Detect::Action);

    t("sys.component_cleanup", "system", "Cleanup",
      "Clean up old Windows Update files",
      "Runs DISM component cleanup to remove superseded update files. This often frees several GB. It can take 5–15 minutes.",
      "Installed updates can no longer be uninstalled afterwards.", Risk::Moderate, false, false,
      vec![Script { apply: "Dism.exe /online /Cleanup-Image /StartComponentCleanup /ResetBase | Select-Object -Last 3", undo: None }],
      Detect::Action);

    v
}
