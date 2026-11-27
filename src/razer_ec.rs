//! Razer Blade embedded-controller access over the laptop's HID feature-report
//! interface (vendor 0x1532). Protocol per the open-source razer-laptop-control
//! and razer-ctl projects: 90-byte reports, class 0x0D = fans/performance.
//!
//! Blades have TWO fan zones (0x01 and 0x02); every fan/mode command is sent to both.

use libloading::Library;
use serde::Serialize;
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

pub const MODE_BALANCED: u8 = 0;
pub const MODE_GAMING: u8 = 1;
pub const MODE_CREATOR: u8 = 2;
pub const MODE_CUSTOM: u8 = 4;

#[derive(Debug, Clone, Serialize)]
pub struct ModelInfo {
    pub pid: u16,
    pub name: String,
    pub min_rpm: u32,
    pub max_rpm: u32,
    pub creator_mode: bool,
    /// Highest CPU boost level the EC accepts (2 = High, 3 = Boost).
    pub max_cpu_boost: u8,
}

fn model_for(pid: u16) -> ModelInfo {
    let (name, min, max, creator, cpu_boost) = match pid {
        0x0245 => ("Razer Blade 15 Advanced (Mid-2019)", 2200, 5300, true, 2),
        0x023A => ("Razer Blade 15 Advanced (2019)", 2200, 5300, false, 2),
        0x0233 | 0x0240 => ("Razer Blade 15 (2018/2019 Base)", 2200, 5300, false, 2),
        0x0253 => ("Razer Blade 15 Advanced (2020)", 2200, 5300, true, 3),
        0x0255 => ("Razer Blade 15 Base (2020)", 2200, 5300, false, 2),
        0x026D => ("Razer Blade 15 Advanced (Early 2021)", 2200, 5300, true, 3),
        0x029D => ("Razer Blade 14 (2023)", 2000, 5000, false, 3),
        0x029F => ("Razer Blade 16 (2023)", 2000, 5000, false, 3),
        _ => ("Razer Blade (unrecognised model)", 2200, 5000, false, 2),
    };
    ModelInfo { pid, name: name.into(), min_rpm: min, max_rpm: max, creator_mode: creator, max_cpu_boost: cpu_boost }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct EcStatus {
    pub connected: bool,
    pub power_mode: u8,
    pub power_mode_name: String,
    pub fan_manual: bool,
    pub fan1_rpm: u32,
    pub fan2_rpm: u32,
    pub cpu_boost: Option<u8>,
    pub gpu_boost: Option<u8>,
}

pub fn mode_name(code: u8) -> String {
    match code {
        MODE_BALANCED => "Balanced".into(),
        MODE_GAMING => "Gaming".into(),
        MODE_CREATOR => "Creator".into(),
        MODE_CUSTOM => "Custom".into(),
        5 => "Silent".into(),
        c => format!("Mode 0x{c:02X}"),
    }
}

// ------------------------------------------------------------- Win32 bits --

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

#[repr(C)]
struct SpDeviceInterfaceData {
    cb_size: u32,
    class_guid: Guid,
    flags: u32,
    reserved: usize,
}

#[repr(C)]
struct SpDeviceInterfaceDetailDataW {
    cb_size: u32,
    device_path: [u16; 512],
}

#[repr(C)]
struct HidpCaps {
    usage: u16,
    usage_page: u16,
    input_len: u16,
    output_len: u16,
    feature_len: u16,
    reserved: [u16; 17],
    rest: [u16; 10],
}

const GUID_DEVINTERFACE_HID: Guid =
    Guid { d1: 0x4D1E55B2, d2: 0xF16F, d3: 0x11CF, d4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30] };
const INVALID: isize = -1;

type FnCreateFileW = unsafe extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, isize) -> isize;
type FnCloseHandle = unsafe extern "system" fn(isize) -> i32;
type FnFeature = unsafe extern "system" fn(isize, *mut u8, u32) -> i32;

struct Api {
    _k32: Library,
    _hid: Library,
    create_file: FnCreateFileW,
    close: FnCloseHandle,
    set_feature: FnFeature,
    get_feature: FnFeature,
}

impl Api {
    fn load() -> Option<Self> {
        unsafe {
            let k32 = Library::new("kernel32.dll").ok()?;
            let hid = Library::new("hid.dll").ok()?;
            Some(Self {
                create_file: *k32.get(b"CreateFileW\0").ok()?,
                close: *k32.get(b"CloseHandle\0").ok()?,
                set_feature: *hid.get(b"HidD_SetFeature\0").ok()?,
                get_feature: *hid.get(b"HidD_GetFeature\0").ok()?,
                _k32: k32,
                _hid: hid,
            })
        }
    }
}

struct Device {
    path: Vec<u16>,
    handle: isize,
}

pub struct RazerEc {
    api: Option<Api>,
    dev: Mutex<Option<Device>>,
    model: Mutex<Option<ModelInfo>>,
}

unsafe impl Send for RazerEc {}
unsafe impl Sync for RazerEc {}

fn find_device() -> Option<(Vec<u16>, u16)> {
    unsafe {
        let setupapi = Library::new("setupapi.dll").ok()?;
        let k32 = Library::new("kernel32.dll").ok()?;
        let hid = Library::new("hid.dll").ok()?;
        type FnGetClassDevs = unsafe extern "system" fn(*const Guid, *const c_void, *const c_void, u32) -> isize;
        type FnEnumIf = unsafe extern "system" fn(isize, *const c_void, *const Guid, u32, *mut SpDeviceInterfaceData) -> i32;
        type FnDetail = unsafe extern "system" fn(isize, *const SpDeviceInterfaceData, *mut SpDeviceInterfaceDetailDataW, u32, *mut u32, *const c_void) -> i32;
        type FnDestroy = unsafe extern "system" fn(isize) -> i32;
        type FnPreparsed = unsafe extern "system" fn(isize, *mut *mut c_void) -> i32;
        type FnFree = unsafe extern "system" fn(*mut c_void) -> i32;
        type FnCaps = unsafe extern "system" fn(*mut c_void, *mut HidpCaps) -> i32;

        let get_class_devs: FnGetClassDevs = *setupapi.get(b"SetupDiGetClassDevsW\0").ok()?;
        let enum_if: FnEnumIf = *setupapi.get(b"SetupDiEnumDeviceInterfaces\0").ok()?;
        let detail_fn: FnDetail = *setupapi.get(b"SetupDiGetDeviceInterfaceDetailW\0").ok()?;
        let destroy: FnDestroy = *setupapi.get(b"SetupDiDestroyDeviceInfoList\0").ok()?;
        let create_file: FnCreateFileW = *k32.get(b"CreateFileW\0").ok()?;
        let close: FnCloseHandle = *k32.get(b"CloseHandle\0").ok()?;
        let preparsed: FnPreparsed = *hid.get(b"HidD_GetPreparsedData\0").ok()?;
        let free: FnFree = *hid.get(b"HidD_FreePreparsedData\0").ok()?;
        let caps_fn: FnCaps = *hid.get(b"HidP_GetCaps\0").ok()?;

        // DIGCF_PRESENT | DIGCF_DEVICEINTERFACE
        let set = get_class_devs(&GUID_DEVINTERFACE_HID, ptr::null(), ptr::null(), 0x12);
        if set == 0 || set == INVALID {
            return None;
        }
        let mut found = None;
        let mut idx = 0u32;
        loop {
            let mut ifd = SpDeviceInterfaceData {
                cb_size: std::mem::size_of::<SpDeviceInterfaceData>() as u32,
                class_guid: GUID_DEVINTERFACE_HID,
                flags: 0,
                reserved: 0,
            };
            if enum_if(set, ptr::null(), &GUID_DEVINTERFACE_HID, idx, &mut ifd) == 0 {
                break;
            }
            idx += 1;
            let mut detail = SpDeviceInterfaceDetailDataW { cb_size: 8, device_path: [0; 512] };
            let mut req = 0u32;
            if detail_fn(set, &ifd, &mut detail, std::mem::size_of::<SpDeviceInterfaceDetailDataW>() as u32, &mut req, ptr::null()) == 0 {
                continue;
            }
            let len = detail.device_path.iter().position(|&c| c == 0).unwrap_or(511);
            let s = String::from_utf16_lossy(&detail.device_path[..len]).to_lowercase();
            if !s.contains("vid_1532") {
                continue;
            }
            let pid = s
                .find("pid_")
                .and_then(|i| u16::from_str_radix(&s[i + 4..i + 8], 16).ok())
                .unwrap_or(0);
            let h = create_file(detail.device_path.as_ptr(), 0, 3, ptr::null(), 3, 0, 0);
            if h == INVALID || h == 0 {
                continue;
            }
            let mut pp: *mut c_void = ptr::null_mut();
            let mut ok = false;
            if preparsed(h, &mut pp) != 0 && !pp.is_null() {
                let mut caps: HidpCaps = std::mem::zeroed();
                caps_fn(pp, &mut caps);
                free(pp);
                ok = caps.feature_len == 91;
            }
            close(h);
            if ok {
                found = Some((detail.device_path[..=len].to_vec(), pid));
                break;
            }
        }
        destroy(set);
        found
    }
}

impl RazerEc {
    pub fn new() -> Self {
        let ec = Self { api: Api::load(), dev: Mutex::new(None), model: Mutex::new(None) };
        let _ = ec.ensure_open();
        ec
    }

    pub fn model(&self) -> Option<ModelInfo> {
        self.model.lock().ok().and_then(|m| m.clone())
    }

    fn ensure_open(&self) -> bool {
        let Some(api) = &self.api else { return false };
        let Ok(mut dev) = self.dev.lock() else { return false };
        if dev.is_some() {
            return true;
        }
        let Some((path, pid)) = find_device() else { return false };
        let h = unsafe { (api.create_file)(path.as_ptr(), 0, 3, ptr::null(), 3, 0, 0) };
        if h == INVALID || h == 0 {
            return false;
        }
        *dev = Some(Device { path, handle: h });
        if let Ok(mut m) = self.model.lock() {
            *m = Some(model_for(pid));
        }
        true
    }

    /// Send one command; returns the 80 argument bytes of a successful reply.
    fn cmd(&self, class: u8, id: u8, args: &[u8]) -> Option<[u8; 80]> {
        if !self.ensure_open() {
            return None;
        }
        let api = self.api.as_ref()?;
        let mut guard = self.dev.lock().ok()?;
        let dev = guard.as_mut()?;

        let mut buf = [0u8; 91]; // [0] = HID report id
        buf[2] = 0x1F; // transaction id
        buf[6] = args.len() as u8;
        buf[7] = class;
        buf[8] = id;
        for (i, &b) in args.iter().take(80).enumerate() {
            buf[9 + i] = b;
        }
        let mut crc = 0u8;
        for b in &buf[3..=88] {
            crc ^= *b;
        }
        buf[89] = crc;

        // The feature-report buffer is shared with every other program talking to
        // the EC (Synapse polls it constantly for lighting). A read can therefore
        // return someone else's reply, so only accept one that echoes OUR
        // transaction id and command, and retry a few times otherwise.
        let debug = std::env::var_os("FF_EC_DEBUG").is_some();
        let mut reopened = false;
        for attempt in 0..10u32 {
            let ok = unsafe { (api.set_feature)(dev.handle, buf.as_mut_ptr(), 91) } != 0;
            if ok {
                // The EC answers within ~1–2 ms; poll quickly so another
                // program's next command doesn't overwrite our reply first.
                for poll in 0..6u32 {
                    thread::sleep(Duration::from_millis(if poll == 0 { 2 } else { 1 }));
                    let mut resp = [0u8; 91];
                    if unsafe { (api.get_feature)(dev.handle, resp.as_mut_ptr(), 91) } == 0 {
                        break;
                    }
                    if debug {
                        eprintln!("EC {:02X}{:02X} try{attempt}.{poll} -> {:02X?}", class, id, &resp[..14]);
                    }
                    if resp[2] == 0x1F && resp[7] == class && resp[8] == id {
                        // resp[1] = status: 0x02 success, 0x01 busy, 0x05 not supported
                        match resp[1] {
                            0x02 => {
                                let mut out = [0u8; 80];
                                out.copy_from_slice(&resp[9..89]);
                                return Some(out);
                            }
                            0x01 => continue,
                            _ => return None,
                        }
                    } else if resp[2] != 0x1F && resp[7] != 0 {
                        // Someone else's reply: our command was overwritten, resend.
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(3 + attempt as u64 * 2));
                continue;
            }
            if !reopened {
                reopened = true;
                // Handle went stale (sleep/resume, USB re-enumeration): reopen once.
                unsafe { (api.close)(dev.handle) };
                let h = unsafe { (api.create_file)(dev.path.as_ptr(), 0, 3, ptr::null(), 3, 0, 0) };
                if h == INVALID || h == 0 {
                    *guard = None;
                    return None;
                }
                dev.handle = h;
            }
        }
        None
    }

    pub fn status(&self) -> EcStatus {
        let Some(m) = self.cmd(0x0D, 0x82, &[0x00, 0x01, 0x00, 0x00]) else {
            return EcStatus { power_mode_name: "Not detected".into(), ..Default::default() };
        };
        let rpm = |zone: u8| self.cmd(0x0D, 0x81, &[0x00, zone, 0x00]).map(|r| r[2] as u32 * 100).unwrap_or(0);
        let mode = m[2];
        let (cpu_boost, gpu_boost) = if mode == MODE_CUSTOM {
            (
                self.cmd(0x0D, 0x87, &[0x00, 0x01, 0x00]).map(|r| r[2]),
                self.cmd(0x0D, 0x87, &[0x00, 0x02, 0x00]).map(|r| r[2]),
            )
        } else {
            (None, None)
        };
        EcStatus {
            connected: true,
            power_mode: mode,
            power_mode_name: mode_name(mode),
            fan_manual: m[3] == 0x01,
            fan1_rpm: rpm(0x01),
            fan2_rpm: rpm(0x02),
            cpu_boost,
            gpu_boost,
        }
    }

    fn set_mode_both(&self, mode: u8, manual: bool) -> bool {
        let f = manual as u8;
        let a = self.cmd(0x0D, 0x02, &[0x00, 0x01, mode, f]).is_some();
        let b = self.cmd(0x0D, 0x02, &[0x00, 0x02, mode, f]).is_some();
        a && b
    }

    fn clamp_rpm(&self, rpm: u32) -> u32 {
        let (lo, hi) = self.model().map(|m| (m.min_rpm, m.max_rpm)).unwrap_or((2200, 5000));
        rpm.clamp(lo, hi)
    }

    /// Lock BOTH fans to `rpm`, keeping the current performance mode.
    pub fn set_fan_rpm(&self, rpm: u32) -> Result<u32, String> {
        let st = self.status();
        if !st.connected {
            return Err("Razer EC not detected".into());
        }
        // Manual fan speed is not accepted in Custom mode; fall back to Gaming.
        let mode = if st.power_mode == MODE_CUSTOM { MODE_GAMING } else { st.power_mode };
        if !st.fan_manual || mode != st.power_mode {
            self.set_mode_both(mode, true);
        }
        let rpm = self.clamp_rpm(rpm);
        let v = (rpm / 100) as u8;
        let a = self.cmd(0x0D, 0x01, &[0x00, 0x01, v]).is_some();
        let b = self.cmd(0x0D, 0x01, &[0x00, 0x02, v]).is_some();
        if a && b {
            Ok(rpm)
        } else if a || b {
            Err(format!("Only {} of 2 fans accepted {} RPM", (a as u8) + (b as u8), rpm))
        } else {
            Err("EC rejected the fan speed".into())
        }
    }

    /// Hand both fans back to the firmware curve.
    pub fn set_fan_auto(&self) -> Result<(), String> {
        let st = self.status();
        if !st.connected {
            return Err("Razer EC not detected".into());
        }
        if self.set_mode_both(st.power_mode, false) {
            Ok(())
        } else {
            Err("EC rejected auto fan mode".into())
        }
    }

    pub fn set_power_mode(&self, mode: u8) -> Result<(), String> {
        let st = self.status();
        if !st.connected {
            return Err("Razer EC not detected".into());
        }
        if mode == MODE_CREATOR && !self.model().map(|m| m.creator_mode).unwrap_or(false) {
            return Err("Creator mode is not supported on this model".into());
        }
        // Custom mode requires automatic fans.
        let manual = st.fan_manual && mode != MODE_CUSTOM;
        if self.set_mode_both(mode, manual) {
            Ok(())
        } else {
            Err(format!("EC rejected {} mode", mode_name(mode)))
        }
    }

    /// CPU/GPU boost levels (Custom mode only). 0 Low, 1 Medium, 2 High, 3 Boost.
    pub fn set_boost(&self, cpu: u8, gpu: u8) -> Result<(u8, u8), String> {
        let max_cpu = self.model().map(|m| m.max_cpu_boost).unwrap_or(2);
        let (cpu, gpu) = (cpu.min(max_cpu), gpu.min(2));
        let st = self.status();
        if st.power_mode != MODE_CUSTOM || st.fan_manual {
            self.set_mode_both(MODE_CUSTOM, false);
        }
        let a = self.cmd(0x0D, 0x07, &[0x00, 0x01, cpu]).is_some();
        let b = self.cmd(0x0D, 0x07, &[0x00, 0x02, gpu]).is_some();
        if a && b {
            Ok((cpu, gpu))
        } else {
            Err("EC rejected the boost levels".into())
        }
    }

    pub fn keyboard_brightness(&self) -> Option<u8> {
        self.cmd(0x03, 0x83, &[0x01, 0x05, 0x00]).map(|r| r[2])
    }

    pub fn set_keyboard_brightness(&self, v: u8) -> Result<(), String> {
        self.cmd(0x03, 0x03, &[0x01, 0x05, v]).map(|_| ()).ok_or_else(|| "Not supported".into())
    }

    pub fn battery_care(&self) -> Option<bool> {
        self.cmd(0x07, 0x92, &[0x00]).map(|r| r[0] & 0x80 != 0)
    }

    pub fn set_battery_care(&self, on: bool) -> Result<(), String> {
        self.cmd(0x07, 0x12, &[if on { 0xD0 } else { 0x50 }])
            .map(|_| ())
            .ok_or_else(|| "Battery care is not supported on this model".into())
    }
}

impl Drop for RazerEc {
    fn drop(&mut self) {
        if let (Some(api), Ok(mut d)) = (&self.api, self.dev.lock()) {
            if let Some(dev) = d.take() {
                unsafe { (api.close)(dev.handle) };
            }
        }
    }
}
