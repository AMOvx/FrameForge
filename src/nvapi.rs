use libloading::Library;
use serde::Serialize;
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x08000000;

// Verified official NVAPI64 DRS IDs on NVIDIA Driver 621.14
pub const SETTING_FRL_FPS: u32 = 0x10835002;
pub const SETTING_POWER_MGMT: u32 = 0x1057EB71;
pub const SETTING_TEXTURE_QUALITY: u32 = 0x00CE2691;
pub const SETTING_THREADED_OPT: u32 = 0x20C1221E;

#[derive(Debug, Clone, Serialize)]
pub struct GpuTelemetry {
    pub name: String,
    pub temp_c: f64,
    pub power_draw_w: f64,
    pub power_limit_w: f64,
    pub core_mhz: u32,
    pub mem_mhz: u32,
    pub util_pct: u32,
    pub pstate: String,
}

#[repr(C)]
struct NvDrsSetting {
    version: u32,
    setting_name: [u16; 2048],
    setting_id: u32,
    setting_type: u32,
    setting_location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined_dword: u32,
    predefined_pad: [u8; 4096],
    current_dword: u32,
    current_pad: [u8; 4096],
}

impl NvDrsSetting {
    fn new(id: u32, val: u32) -> Self {
        Self {
            version: (std::mem::size_of::<Self>() as u32) | (1 << 16),
            setting_name: [0u16; 2048],
            setting_id: id,
            setting_type: 0,
            setting_location: 0,
            is_current_predefined: 0,
            is_predefined_valid: 0,
            predefined_dword: 0,
            predefined_pad: [0u8; 4096],
            current_dword: val,
            current_pad: [0u8; 4096],
        }
    }
}

pub struct NvApiController {
    _lib: Option<Library>,
    fn_create: Option<unsafe extern "C" fn(*mut *mut c_void) -> i32>,
    fn_destroy: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    fn_load: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    fn_save: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    fn_base: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>,
    fn_get: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut NvDrsSetting) -> i32>,
    fn_set: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut NvDrsSetting) -> i32>,
}

unsafe impl Send for NvApiController {}
unsafe impl Sync for NvApiController {}

impl NvApiController {
    pub fn new() -> Self {
        unsafe {
            let Ok(lib) = Library::new("nvapi64.dll") else {
                return Self::empty();
            };
            type FnQuery = unsafe extern "C" fn(u32) -> *const c_void;
            let Ok(query) = lib.get::<FnQuery>(b"nvapi_QueryInterface\0") else {
                return Self::empty();
            };

            let p_init = query(0x0150E828);
            if p_init.is_null() {
                return Self::empty();
            }
            let init_fn: unsafe extern "C" fn() -> i32 = std::mem::transmute(p_init);
            if init_fn() != 0 {
                return Self::empty();
            }

            let get_ptr = |id: u32| -> Option<*const c_void> {
                let p = query(id);
                if p.is_null() { None } else { Some(p) }
            };

            let fn_create = get_ptr(0x0694D52E).map(|p| std::mem::transmute(p));
            let fn_destroy = get_ptr(0xDAD9CFF8).map(|p| std::mem::transmute(p));
            let fn_load = get_ptr(0x375DBD6B).map(|p| std::mem::transmute(p));
            let fn_save = get_ptr(0xFCBC7E14).map(|p| std::mem::transmute(p));
            let fn_base = get_ptr(0xDA8466A0).map(|p| std::mem::transmute(p));
            let fn_get = get_ptr(0x73BF8338).map(|p| std::mem::transmute(p));
            let fn_set = get_ptr(0x577DD202).map(|p| std::mem::transmute(p));

            Self {
                _lib: Some(lib),
                fn_create,
                fn_destroy,
                fn_load,
                fn_save,
                fn_base,
                fn_get,
                fn_set,
            }
        }
    }

    fn empty() -> Self {
        Self {
            _lib: None,
            fn_create: None,
            fn_destroy: None,
            fn_load: None,
            fn_save: None,
            fn_base: None,
            fn_get: None,
            fn_set: None,
        }
    }

    pub fn get_global_fps_limit(&self) -> i32 {
        let (Some(create), Some(destroy), Some(load), Some(base), Some(get)) =
            (self.fn_create, self.fn_destroy, self.fn_load, self.fn_base, self.fn_get)
        else {
            return -1;
        };

        unsafe {
            let mut sess: *mut c_void = std::ptr::null_mut();
            if create(&mut sess) != 0 {
                return -1;
            }
            let mut result = 0i32;
            if load(sess) == 0 {
                let mut prof: *mut c_void = std::ptr::null_mut();
                if base(sess, &mut prof) == 0 {
                    let mut s = NvDrsSetting::new(SETTING_FRL_FPS, 0);
                    if get(sess, prof, SETTING_FRL_FPS, &mut s) == 0 {
                        result = s.current_dword as i32;
                    }
                }
            }
            destroy(sess);
            result
        }
    }

    pub fn set_global_fps_limit(&self, fps: u32) -> Result<String, String> {
        let val = if fps == 0 { 0 } else { fps.clamp(20, 1000) };
        self.set_settings(&[(SETTING_FRL_FPS, val)])?;
        if val == 0 {
            Ok("NVIDIA Driver FPS Limit: UNCAPPED (0)".into())
        } else {
            Ok(format!("NVIDIA Driver FPS Limit set to {} FPS (MW4, Warzone & all games)", val))
        }
    }

    pub fn apply_max_perf_profile(&self) -> Result<String, String> {
        self.set_settings(&[
            (SETTING_POWER_MGMT, 1),
            (SETTING_TEXTURE_QUALITY, 0x14),
            (SETTING_THREADED_OPT, 1),
        ])?;
        Ok("NVIDIA DRS: Prefer Maximum Performance, High-Perf Textures, Threaded Opt ON".into())
    }

    pub fn restore_default_profile(&self) -> Result<String, String> {
        self.set_settings(&[
            (SETTING_POWER_MGMT, 5),
            (SETTING_TEXTURE_QUALITY, 0),
            (SETTING_THREADED_OPT, 0),
        ])?;
        Ok("NVIDIA DRS settings restored to defaults.".into())
    }

    fn set_settings(&self, items: &[(u32, u32)]) -> Result<(), String> {
        let (Some(create), Some(destroy), Some(load), Some(save), Some(base), Some(set)) = (
            self.fn_create,
            self.fn_destroy,
            self.fn_load,
            self.fn_save,
            self.fn_base,
            self.fn_set,
        ) else {
            return Err("NVAPI64 not initialized.".into());
        };

        unsafe {
            let mut sess: *mut c_void = std::ptr::null_mut();
            if create(&mut sess) != 0 {
                return Err("NVAPI CreateSession failed".into());
            }
            let res = (|| -> Result<(), String> {
                if load(sess) != 0 {
                    return Err("NVAPI LoadSettings failed".into());
                }
                let mut prof: *mut c_void = std::ptr::null_mut();
                if base(sess, &mut prof) != 0 {
                    return Err("NVAPI GetBaseProfile failed".into());
                }
                let mut applied = 0;
                for &(id, val) in items {
                    let mut s = NvDrsSetting::new(id, val);
                    if set(sess, prof, &mut s) == 0 {
                        applied += 1;
                    }
                }
                if applied == 0 {
                    return Err("No NVAPI settings accepted".into());
                }
                if save(sess) != 0 {
                    return Err("NVAPI SaveSettings failed".into());
                }
                Ok(())
            })();
            destroy(sess);
            res
        }
    }

    pub fn read_live_telemetry(&self) -> Option<GpuTelemetry> {
        let out = Command::new("nvidia-smi")
            .args([
                "--query-gpu=name,temperature.gpu,power.draw,power.limit,clocks.gr,clocks.mem,utilization.gpu,pstate",
                "--format=csv,noheader,nounits",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;

        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 8 {
            return None;
        }
        Some(GpuTelemetry {
            name: parts[0].trim().to_string(),
            temp_c: parts[1].trim().parse().unwrap_or(0.0),
            power_draw_w: parts[2].trim().parse().unwrap_or(0.0),
            power_limit_w: parts[3].trim().parse().unwrap_or(0.0),
            core_mhz: parts[4].trim().parse().unwrap_or(0),
            mem_mhz: parts[5].trim().parse().unwrap_or(0),
            util_pct: parts[6].trim().parse().unwrap_or(0),
            pstate: parts[7].trim().to_string(),
        })
    }
}
