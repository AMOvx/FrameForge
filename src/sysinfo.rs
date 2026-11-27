//! Native, zero-spawn system telemetry: CPU, RAM, processes and NVIDIA GPU (NVML).
//! Everything here is a direct Win32/NVML call costing well under a millisecond.

use libloading::Library;
use serde::Serialize;
use std::ffi::c_void;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCollectQueryData, PdhGetFormattedCounterValue, PdhOpenQueryW,
    PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetSystemTimes;
use winreg::enums::HKEY_LOCAL_MACHINE;
use winreg::RegKey;

#[derive(Debug, Clone, Serialize, Default)]
pub struct GpuInfo {
    pub name: String,
    pub temp_c: u32,
    pub power_w: f64,
    pub power_limit_w: f64,
    pub core_mhz: u32,
    pub mem_mhz: u32,
    pub util_pct: u32,
    pub pstate: u32,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SysInfo {
    pub cpu_name: String,
    pub cpu_load_pct: f64,
    pub cpu_mhz: u32,
    pub ram_total_gb: f64,
    pub ram_used_gb: f64,
    pub ram_avail_mb: u64,
    pub process_count: u32,
    pub svchost_count: u32,
    pub gpu: Option<GpuInfo>,
}

struct CpuState {
    last_idle: u64,
    last_total: u64,
    pdh_query: isize,
    pdh_counter: isize,
    last_at: Option<std::time::Instant>,
    last_val: (f64, u32),
}

pub struct SysMonitor {
    cpu: Mutex<CpuState>,
    base_mhz: u32,
    cpu_name: String,
    nvml: Option<Nvml>,
}

unsafe impl Send for SysMonitor {}
unsafe impl Sync for SysMonitor {}

fn ft(f: &FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

impl SysMonitor {
    pub fn new() -> Self {
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let (cpu_name, base_mhz) = hklm
            .open_subkey(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0")
            .map(|k| {
                let name: String = k.get_value("ProcessorNameString").unwrap_or_default();
                let mhz: u32 = k.get_value("~MHz").unwrap_or(0);
                (name.trim().to_string(), mhz)
            })
            .unwrap_or_default();

        let mut q: isize = 0;
        let mut c: isize = 0;
        unsafe {
            if PdhOpenQueryW(std::ptr::null(), 0, &mut q as *mut isize as *mut _) == 0 {
                let path = crate::util::wide(r"\Processor Information(_Total)\% Processor Performance");
                if PdhAddEnglishCounterW(q as _, path.as_ptr(), 0, &mut c as *mut isize as *mut _) != 0 {
                    c = 0;
                }
                PdhCollectQueryData(q as _);
            }
        }

        let mon = Self {
            cpu: Mutex::new(CpuState { last_idle: 0, last_total: 0, pdh_query: q, pdh_counter: c, last_at: None, last_val: (0.0, base_mhz) }),
            base_mhz,
            cpu_name,
            nvml: Nvml::load(),
        };
        let _ = mon.cpu_load();
        mon
    }

    pub fn has_nvidia(&self) -> bool {
        self.nvml.is_some()
    }

    /// CPU load since the previous call (0–100).
    pub fn cpu_load(&self) -> (f64, u32) {
        let mut idle = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut kernel = idle;
        let mut user = idle;
        let Ok(mut st) = self.cpu.lock() else { return (0.0, 0) };
        // Several callers per tick: re-use a sample younger than 700 ms.
        if let Some(t) = st.last_at {
            if t.elapsed().as_millis() < 700 {
                return st.last_val;
            }
        }
        let mut load = 0.0;
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0 {
            let i = ft(&idle);
            let t = ft(&kernel) + ft(&user);
            let (di, dt) = (i.saturating_sub(st.last_idle), t.saturating_sub(st.last_total));
            if dt > 0 && st.last_total > 0 {
                load = (1.0 - di as f64 / dt as f64) * 100.0;
            }
            st.last_idle = i;
            st.last_total = t;
        }
        let mut mhz = self.base_mhz;
        if st.pdh_query != 0 && st.pdh_counter != 0 {
            unsafe {
                if PdhCollectQueryData(st.pdh_query as _) == 0 {
                    let mut val: PDH_FMT_COUNTERVALUE = std::mem::zeroed();
                    if PdhGetFormattedCounterValue(st.pdh_counter as _, PDH_FMT_DOUBLE, std::ptr::null_mut(), &mut val) == 0 {
                        let pct = val.Anonymous.doubleValue;
                        if pct > 0.0 {
                            mhz = (self.base_mhz as f64 * pct / 100.0).round() as u32;
                        }
                    }
                }
            }
        }
        st.last_at = Some(std::time::Instant::now());
        st.last_val = (load.clamp(0.0, 100.0), mhz);
        st.last_val
    }

    pub fn memory() -> (f64, f64, u64) {
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
            return (0.0, 0.0, 0);
        }
        let gb = 1024.0 * 1024.0 * 1024.0;
        (
            m.ullTotalPhys as f64 / gb,
            (m.ullTotalPhys - m.ullAvailPhys) as f64 / gb,
            m.ullAvailPhys / (1024 * 1024),
        )
    }

    pub fn gpu(&self) -> Option<GpuInfo> {
        self.nvml.as_ref().and_then(|n| n.read())
    }

    pub fn snapshot(&self) -> SysInfo {
        let (cpu_load_pct, cpu_mhz) = self.cpu_load();
        let (ram_total_gb, ram_used_gb, ram_avail_mb) = Self::memory();
        let procs = process_names();
        let svchost_count = procs.iter().filter(|p| p.eq_ignore_ascii_case("svchost.exe")).count() as u32;
        SysInfo {
            cpu_name: self.cpu_name.clone(),
            cpu_load_pct,
            cpu_mhz,
            ram_total_gb,
            ram_used_gb,
            ram_avail_mb,
            process_count: procs.len() as u32,
            svchost_count,
            gpu: self.gpu(),
        }
    }
}

/// Lower-case executable names of all running processes (Toolhelp snapshot, ~1 ms).
pub fn process_names() -> Vec<String> {
    let mut out = Vec::with_capacity(300);
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push(String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase());
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

// ---------------------------------------------------------------- NVML ----

type NvmlRet = i32;
type Dev = *mut c_void;

struct Nvml {
    _lib: Library,
    dev: Dev,
    name: String,
    get_temp: unsafe extern "C" fn(Dev, u32, *mut u32) -> NvmlRet,
    get_power: unsafe extern "C" fn(Dev, *mut u32) -> NvmlRet,
    get_limit: unsafe extern "C" fn(Dev, *mut u32) -> NvmlRet,
    get_clock: unsafe extern "C" fn(Dev, u32, *mut u32) -> NvmlRet,
    get_util: unsafe extern "C" fn(Dev, *mut [u32; 2]) -> NvmlRet,
    get_pstate: unsafe extern "C" fn(Dev, *mut u32) -> NvmlRet,
}

impl Nvml {
    fn load() -> Option<Self> {
        unsafe {
            let lib = Library::new("nvml.dll")
                .or_else(|_| Library::new(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll"))
                .ok()?;
            let init: unsafe extern "C" fn() -> NvmlRet = *lib.get(b"nvmlInit_v2\0").ok()?;
            if init() != 0 {
                return None;
            }
            let by_index: unsafe extern "C" fn(u32, *mut Dev) -> NvmlRet =
                *lib.get(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?;
            let mut dev: Dev = std::ptr::null_mut();
            if by_index(0, &mut dev) != 0 {
                return None;
            }
            let get_name: unsafe extern "C" fn(Dev, *mut u8, u32) -> NvmlRet =
                *lib.get(b"nvmlDeviceGetName\0").ok()?;
            let mut buf = [0u8; 96];
            get_name(dev, buf.as_mut_ptr(), buf.len() as u32);
            let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
            let name = String::from_utf8_lossy(&buf[..len]).to_string();
            Some(Self {
                get_temp: *lib.get(b"nvmlDeviceGetTemperature\0").ok()?,
                get_power: *lib.get(b"nvmlDeviceGetPowerUsage\0").ok()?,
                get_limit: *lib.get(b"nvmlDeviceGetEnforcedPowerLimit\0").ok()?,
                get_clock: *lib.get(b"nvmlDeviceGetClockInfo\0").ok()?,
                get_util: *lib.get(b"nvmlDeviceGetUtilizationRates\0").ok()?,
                get_pstate: *lib.get(b"nvmlDeviceGetPerformanceState\0").ok()?,
                _lib: lib,
                dev,
                name,
            })
        }
    }

    fn read(&self) -> Option<GpuInfo> {
        unsafe {
            let mut temp = 0u32;
            if (self.get_temp)(self.dev, 0, &mut temp) != 0 {
                return None;
            }
            let (mut p, mut l, mut gr, mut mem, mut ps) = (0u32, 0u32, 0u32, 0u32, 0u32);
            let mut util = [0u32; 2];
            (self.get_power)(self.dev, &mut p);
            (self.get_limit)(self.dev, &mut l);
            (self.get_clock)(self.dev, 0, &mut gr); // NVML_CLOCK_GRAPHICS
            (self.get_clock)(self.dev, 2, &mut mem); // NVML_CLOCK_MEM
            (self.get_util)(self.dev, &mut util);
            (self.get_pstate)(self.dev, &mut ps);
            Some(GpuInfo {
                name: self.name.clone(),
                temp_c: temp,
                power_w: p as f64 / 1000.0,
                power_limit_w: l as f64 / 1000.0,
                core_mhz: gr,
                mem_mhz: mem,
                util_pct: util[0],
                pstate: ps,
            })
        }
    }
}
