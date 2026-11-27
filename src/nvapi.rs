//! NVIDIA driver settings (DRS) through nvapi64.dll: global frame-rate limiter.

use libloading::Library;
use std::ffi::c_void;

pub const SETTING_FRL_FPS: u32 = 0x1083_5002;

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
    fn boxed(id: u32, val: u32) -> Box<Self> {
        // ~12 KB: keep it off the stack.
        let mut s: Box<Self> = unsafe { Box::new(std::mem::zeroed()) };
        s.version = (std::mem::size_of::<Self>() as u32) | (1 << 16);
        s.setting_id = id;
        s.current_dword = val;
        s
    }
}

type P = *mut c_void;

pub struct NvApi {
    _lib: Option<Library>,
    create: Option<unsafe extern "C" fn(*mut P) -> i32>,
    destroy: Option<unsafe extern "C" fn(P) -> i32>,
    load: Option<unsafe extern "C" fn(P) -> i32>,
    save: Option<unsafe extern "C" fn(P) -> i32>,
    base: Option<unsafe extern "C" fn(P, *mut P) -> i32>,
    get: Option<unsafe extern "C" fn(P, P, u32, *mut NvDrsSetting) -> i32>,
    set: Option<unsafe extern "C" fn(P, P, *mut NvDrsSetting) -> i32>,
}

unsafe impl Send for NvApi {}
unsafe impl Sync for NvApi {}

impl NvApi {
    pub fn new() -> Self {
        let empty = Self { _lib: None, create: None, destroy: None, load: None, save: None, base: None, get: None, set: None };
        unsafe {
            let Ok(lib) = Library::new("nvapi64.dll") else { return empty };
            let Ok(query) = lib.get::<unsafe extern "C" fn(u32) -> *const c_void>(b"nvapi_QueryInterface\0") else {
                return empty;
            };
            let query = *query;
            let init = query(0x0150_E828);
            if init.is_null() {
                return empty;
            }
            let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(init);
            if init() != 0 {
                return empty;
            }
            let f = |id: u32| {
                let p = query(id);
                if p.is_null() { None } else { Some(p) }
            };
            Self {
                create: f(0x0694_D52E).map(|p| std::mem::transmute(p)),
                destroy: f(0xDAD9_CFF8).map(|p| std::mem::transmute(p)),
                load: f(0x375D_BD6B).map(|p| std::mem::transmute(p)),
                save: f(0xFCBC_7E14).map(|p| std::mem::transmute(p)),
                base: f(0xDA84_66A0).map(|p| std::mem::transmute(p)),
                get: f(0x73BF_8338).map(|p| std::mem::transmute(p)),
                set: f(0x577D_D202).map(|p| std::mem::transmute(p)),
                _lib: Some(lib),
            }
        }
    }

    pub fn available(&self) -> bool {
        self.set.is_some()
    }

    fn with_base<T>(&self, write: bool, f: impl FnOnce(P, P) -> Result<T, String>) -> Result<T, String> {
        let (Some(create), Some(destroy), Some(load), Some(save), Some(base)) =
            (self.create, self.destroy, self.load, self.save, self.base)
        else {
            return Err("NVIDIA driver API not available".into());
        };
        unsafe {
            let mut s: P = std::ptr::null_mut();
            if create(&mut s) != 0 {
                return Err("NVAPI session failed".into());
            }
            let r = (|| {
                if load(s) != 0 {
                    return Err("NVAPI could not load settings".to_string());
                }
                let mut prof: P = std::ptr::null_mut();
                if base(s, &mut prof) != 0 {
                    return Err("NVAPI base profile not found".into());
                }
                let v = f(s, prof)?;
                if write && save(s) != 0 {
                    return Err("NVAPI could not save settings".into());
                }
                Ok(v)
            })();
            destroy(s);
            r
        }
    }

    pub fn get_dword(&self, id: u32) -> Option<u32> {
        let get = self.get?;
        self.with_base(false, |s, p| unsafe {
            let mut st = NvDrsSetting::boxed(id, 0);
            if get(s, p, id, &mut *st) == 0 { Ok(st.current_dword) } else { Err("unset".into()) }
        })
        .ok()
    }

    pub fn set_dword(&self, id: u32, val: u32) -> Result<(), String> {
        let set = self.set.ok_or("NVIDIA driver API not available")?;
        self.with_base(true, |s, p| unsafe {
            let mut st = NvDrsSetting::boxed(id, val);
            if set(s, p, &mut *st) == 0 { Ok(()) } else { Err("Driver rejected the setting".into()) }
        })
    }

    /// 0 = unlimited.
    pub fn fps_limit(&self) -> i32 {
        self.get_dword(SETTING_FRL_FPS).map(|v| v as i32).unwrap_or(if self.available() { 0 } else { -1 })
    }

    pub fn set_fps_limit(&self, fps: u32) -> Result<u32, String> {
        let v = if fps == 0 { 0 } else { fps.clamp(20, 1000) };
        self.set_dword(SETTING_FRL_FPS, v).map(|_| v)
    }
}
