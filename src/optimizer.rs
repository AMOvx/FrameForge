use libloading::Library;
use serde::Serialize;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use winreg::enums::*;
use winreg::RegKey;

const CREATE_NO_WINDOW: u32 = 0x08000000;
const GUID_PERFBOOSTMODE: &str = "be337238-0d82-4146-a960-4f3749d470c7";

#[derive(Debug, Clone, Serialize)]
pub struct SystemTelemetry {
    pub cpu_load_pct: f64,
    pub cpu_freq_mhz: u32,
    pub ram_used_gb: f64,
    pub ram_total_gb: f64,
    pub ram_free_gb: f64,
    pub timer_1ms: bool,
}

#[repr(C)]
struct MemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

pub struct SystemOptimizer {
    timer_1ms: AtomicBool,
}

impl SystemOptimizer {
    pub fn new() -> Self {
        Self {
            timer_1ms: AtomicBool::new(false),
        }
    }

    pub fn set_1ms_timer(&self, enable: bool) {
        let currently = self.timer_1ms.load(Ordering::Relaxed);
        if enable == currently {
            return;
        }
        unsafe {
            if let Ok(lib) = Library::new("winmm.dll") {
                type FnTimer = unsafe extern "system" fn(u32) -> u32;
                if enable {
                    if let Ok(f) = lib.get::<FnTimer>(b"timeBeginPeriod\0") {
                        f(1);
                        self.timer_1ms.store(true, Ordering::Relaxed);
                    }
                } else if let Ok(f) = lib.get::<FnTimer>(b"timeEndPeriod\0") {
                    f(1);
                    self.timer_1ms.store(false, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn read_telemetry(&self) -> SystemTelemetry {
        let (ram_total_gb, ram_free_gb) = Self::read_ram();
        let (cpu_load_pct, cpu_freq_mhz) = Self::read_cpu_fast();
        SystemTelemetry {
            cpu_load_pct,
            cpu_freq_mhz,
            ram_used_gb: (ram_total_gb - ram_free_gb).max(0.0),
            ram_total_gb,
            ram_free_gb,
            timer_1ms: self.timer_1ms.load(Ordering::Relaxed),
        }
    }

    fn read_ram() -> (f64, f64) {
        unsafe {
            if let Ok(lib) = Library::new("kernel32.dll") {
                type FnMem = unsafe extern "system" fn(*mut MemoryStatusEx) -> i32;
                if let Ok(f) = lib.get::<FnMem>(b"GlobalMemoryStatusEx\0") {
                    let mut st = MemoryStatusEx {
                        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
                        dw_memory_load: 0,
                        ull_total_phys: 0,
                        ull_avail_phys: 0,
                        ull_total_page_file: 0,
                        ull_avail_page_file: 0,
                        ull_total_virtual: 0,
                        ull_avail_virtual: 0,
                        ull_avail_extended_virtual: 0,
                    };
                    if f(&mut st) != 0 {
                        let gb = 1024.0 * 1024.0 * 1024.0;
                        return (st.ull_total_phys as f64 / gb, st.ull_avail_phys as f64 / gb);
                    }
                }
            }
        }
        (16.0, 8.0)
    }

    fn read_cpu_fast() -> (f64, u32) {
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "$p=Get-CimInstance Win32_PerfFormattedData_Counters_ProcessorInformation | Where-Object Name -eq '_Total'; \"$($p.PercentProcessorUtility),$([math]::Round($p.ProcessorFrequency * $p.PercentProcessorPerformance / 100))\"",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        if let Ok(o) = out {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let mut it = s.split(',');
            let load = it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0).clamp(0.0, 100.0);
            let mhz = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(2601);
            return (load, mhz);
        }
        (0.0, 2601)
    }

    pub fn apply_max_power_tweaks(&self) -> Vec<String> {
        let mut log = Vec::new();
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMAX", "100"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMIN", "5"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "CPMINCORES", "100"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", GUID_PERFBOOSTMODE, "2"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PCIEXPRESS", "ASPM", "0"]);
        Self::powercfg(&["/setactive", "SCHEME_CURRENT"]);
        log.push("Power Plan: Aggressive Turbo 100%, Cores Unparked, PCIe ASPM OFF, Idle Min 5%.".into());

        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        if let Ok((k, _)) = hklm.create_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile") {
            let _ = k.set_value("SystemResponsiveness", &0u32);
            let _ = k.set_value("NetworkThrottlingIndex", &0xFFFFFFFFu32);
        }
        if let Ok((k, _)) = hklm.create_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks\Games") {
            let _ = k.set_value("GPU Priority", &8u32);
            let _ = k.set_value("Priority", &6u32);
            let _ = k.set_value("Scheduling Category", &"High");
            let _ = k.set_value("SFIO Priority", &"High");
            log.push("Kernel MMCSS: Games GPU Priority=8, CPU Priority=6, SystemResponsiveness=0.".into());
        }
        if let Ok((k, _)) = hklm.create_subkey(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers") {
            let _ = k.set_value("HwSchMode", &2u32);
        }
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok((k, _)) = hkcu.create_subkey(r"Software\Microsoft\GameBar") {
            let _ = k.set_value("AutoGameModeEnabled", &1u32);
            let _ = k.set_value("AllowAutoGameMode", &1u32);
        }
        log.push("Graphics Kernel: HAGS Enabled (HwSchMode=2) & Windows Game Mode ON.".into());

        self.set_1ms_timer(true);
        log.push("Kernel Timer: Locked to 1.0 ms resolution for smooth MW4/Warzone frame pacing.".into());

        let boosted = self.boost_running_games();
        if boosted > 0 {
            log.push(format!("Process Booster: Elevated {} active CoD/MW4 process(es) to HIGH priority.", boosted));
        }
        log
    }

    pub fn restore_default_tweaks(&self) -> Vec<String> {
        let mut log = Vec::new();
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMAX", "100"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMIN", "5"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "CPMINCORES", "10"]);
        Self::powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PCIEXPRESS", "ASPM", "1"]);
        Self::powercfg(&["/setactive", "SCHEME_CURRENT"]);
        log.push("Power Plan: Restored balanced idle, core parking, and PCIe ASPM defaults.".into());

        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        if let Ok((k, _)) = hklm.create_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile") {
            let _ = k.set_value("SystemResponsiveness", &20u32);
            let _ = k.set_value("NetworkThrottlingIndex", &10u32);
        }
        if let Ok((k, _)) = hklm.create_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks\Games") {
            let _ = k.set_value("GPU Priority", &8u32);
            let _ = k.set_value("Priority", &2u32);
            let _ = k.set_value("Scheduling Category", &"Medium");
            let _ = k.set_value("SFIO Priority", &"Normal");
        }
        if let Ok(k) = hklm.open_subkey_with_flags(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers", KEY_WRITE) {
            let _ = k.delete_value("HwSchMode");
        }
        self.set_1ms_timer(false);
        log.push("Kernel MMCSS, HAGS & Timer restored to Windows defaults.".into());
        log
    }

    pub fn boost_running_games(&self) -> u32 {
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "$n=@('cod','ModernWarfare','iw8mp64_ship','iw8sp64_ship','iw4mp','iw4sp','iw4x','CallOfDuty','Warzone'); $c=0; Get-Process -Name $n -ErrorAction SilentlyContinue | ForEach-Object { if ($_.PriorityClass -ne 'High') { $_.PriorityClass='High'; $c++ } }; $c",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        out.ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().ok())
            .unwrap_or(0)
    }

    pub fn trim_background_ram_mb(&self) -> f64 {
        let (_, before_free) = Self::read_ram();
        let _ = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "Add-Type -MemberDefinition '[DllImport(\"psapi.dll\")] public static extern bool EmptyWorkingSet(IntPtr h);' -Name PsApi -Namespace Win32; $skip=@('dwm','audiodg','explorer','svchost','csrss','lsass','services','cod','ModernWarfare','iw8mp64_ship','iw4mp','BladeTurboRust'); $win=$env:SystemRoot; Get-Process | ForEach-Object { try { if ($_.Id -gt 4 -and $skip -notcontains $_.ProcessName -and -not $_.ProcessName.StartsWith('Razer') -and $_.Path -and -not $_.Path.StartsWith($win,'OrdinalIgnoreCase')) { [Win32.PsApi]::EmptyWorkingSet($_.Handle) | Out-Null } } catch {} }",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let (_, after_free) = Self::read_ram();
        ((after_free - before_free) * 1024.0).max(0.0)
    }

    fn powercfg(args: &[&str]) {
        let _ = Command::new("powercfg.exe")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
}

impl Drop for SystemOptimizer {
    fn drop(&mut self) {
        self.set_1ms_timer(false);
    }
}
