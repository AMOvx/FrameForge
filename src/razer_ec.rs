use libloading::Library;
use serde::Serialize;
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct RazerEcStatus {
    pub connected: bool,
    pub power_mode_code: u8,
    pub power_mode_name: String,
    pub is_manual_fan: bool,
    pub fan_rpm: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct SpDeviceInterfaceData {
    cb_size: u32,
    interface_class_guid: Guid,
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
    input_report_byte_length: u16,
    output_report_byte_length: u16,
    feature_report_byte_length: u16,
    reserved: [u16; 17],
    number_link_collection_nodes: u16,
    number_input_button_caps: u16,
    number_input_value_caps: u16,
    number_input_data_indices: u16,
    number_output_button_caps: u16,
    number_output_value_caps: u16,
    number_output_data_indices: u16,
    number_feature_button_caps: u16,
    number_feature_value_caps: u16,
    number_feature_data_indices: u16,
}

const GUID_DEVINTERFACE_HID: Guid = Guid {
    data1: 0x4D1E55B2,
    data2: 0xF16F,
    data3: 0x11CF,
    data4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30],
};

const INVALID_HANDLE: isize = -1;

pub struct RazerEcController {
    lock: Mutex<Option<Vec<u16>>>,
}

impl RazerEcController {
    pub fn new() -> Self {
        Self {
            lock: Mutex::new(None),
        }
    }

    fn find_device_path_w() -> Option<Vec<u16>> {
        unsafe {
            let setupapi = Library::new("setupapi.dll").ok()?;
            let kernel32 = Library::new("kernel32.dll").ok()?;
            let hid = Library::new("hid.dll").ok()?;

            type FnGetClassDevs = unsafe extern "system" fn(*const Guid, *const c_void, *const c_void, u32) -> isize;
            type FnEnumIf = unsafe extern "system" fn(isize, *const c_void, *const Guid, u32, *mut SpDeviceInterfaceData) -> i32;
            type FnGetDetail = unsafe extern "system" fn(isize, *const SpDeviceInterfaceData, *mut SpDeviceInterfaceDetailDataW, u32, *mut u32, *const c_void) -> i32;
            type FnDestroy = unsafe extern "system" fn(isize) -> i32;
            type FnCreateFileW = unsafe extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, isize) -> isize;
            type FnCloseHandle = unsafe extern "system" fn(isize) -> i32;
            type FnGetPreparsed = unsafe extern "system" fn(isize, *mut *mut c_void) -> i32;
            type FnFreePreparsed = unsafe extern "system" fn(*mut c_void) -> i32;
            type FnGetCaps = unsafe extern "system" fn(*mut c_void, *mut HidpCaps) -> i32;

            let get_class_devs: libloading::Symbol<FnGetClassDevs> = setupapi.get(b"SetupDiGetClassDevsW\0").ok()?;
            let enum_if: libloading::Symbol<FnEnumIf> = setupapi.get(b"SetupDiEnumDeviceInterfaces\0").ok()?;
            let get_detail: libloading::Symbol<FnGetDetail> = setupapi.get(b"SetupDiGetDeviceInterfaceDetailW\0").ok()?;
            let destroy_list: libloading::Symbol<FnDestroy> = setupapi.get(b"SetupDiDestroyDeviceInfoList\0").ok()?;
            let create_file: libloading::Symbol<FnCreateFileW> = kernel32.get(b"CreateFileW\0").ok()?;
            let close_handle: libloading::Symbol<FnCloseHandle> = kernel32.get(b"CloseHandle\0").ok()?;
            let get_preparsed: libloading::Symbol<FnGetPreparsed> = hid.get(b"HidD_GetPreparsedData\0").ok()?;
            let free_preparsed: libloading::Symbol<FnFreePreparsed> = hid.get(b"HidD_FreePreparsedData\0").ok()?;
            let get_caps: libloading::Symbol<FnGetCaps> = hid.get(b"HidP_GetCaps\0").ok()?;

            let set = get_class_devs(&GUID_DEVINTERFACE_HID, ptr::null(), ptr::null(), 0x12);
            if set == 0 || set == INVALID_HANDLE {
                return None;
            }

            let mut found: Option<Vec<u16>> = None;
            let mut idx = 0u32;
            loop {
                let mut if_data = SpDeviceInterfaceData {
                    cb_size: std::mem::size_of::<SpDeviceInterfaceData>() as u32,
                    interface_class_guid: GUID_DEVINTERFACE_HID,
                    flags: 0,
                    reserved: 0,
                };
                if enum_if(set, ptr::null(), &GUID_DEVINTERFACE_HID, idx, &mut if_data) == 0 {
                    break;
                }
                idx += 1;

                let mut detail = SpDeviceInterfaceDetailDataW {
                    cb_size: 8, // 64-bit Windows SP_DEVICE_INTERFACE_DETAIL_DATA_W cbSize
                    device_path: [0u16; 512],
                };
                let mut req = 0u32;
                if get_detail(
                    set,
                    &if_data,
                    &mut detail,
                    std::mem::size_of::<SpDeviceInterfaceDetailDataW>() as u32,
                    &mut req,
                    ptr::null(),
                ) != 0
                {
                    let len = detail.device_path.iter().position(|&c| c == 0).unwrap_or(512);
                    let path_str = String::from_utf16_lossy(&detail.device_path[..len]).to_lowercase();
                    if !path_str.contains("vid_1532") {
                        continue;
                    }

                    let h = create_file(detail.device_path.as_ptr(), 0, 3, ptr::null(), 3, 0, 0);
                    if h == INVALID_HANDLE || h == 0 {
                        continue;
                    }

                    let mut pp: *mut c_void = ptr::null_mut();
                    if get_preparsed(h, &mut pp) != 0 && !pp.is_null() {
                        let mut caps: HidpCaps = std::mem::zeroed();
                        get_caps(pp, &mut caps);
                        free_preparsed(pp);
                        if caps.feature_report_byte_length == 91 {
                            found = Some(detail.device_path[..=len].to_vec());
                            close_handle(h);
                            break;
                        }
                    }
                    close_handle(h);
                }
            }

            destroy_list(set);
            found
        }
    }

    fn send_command(&self, cmd_class: u8, cmd_id: u8, args: &[u8]) -> Option<[u8; 91]> {
        let mut guard = self.lock.lock().ok()?;
        if guard.is_none() {
            *guard = Self::find_device_path_w();
        }
        let path = guard.as_ref()?;

        unsafe {
            let kernel32 = Library::new("kernel32.dll").ok()?;
            let hid = Library::new("hid.dll").ok()?;

            type FnCreateFileW = unsafe extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, isize) -> isize;
            type FnCloseHandle = unsafe extern "system" fn(isize) -> i32;
            type FnFeature = unsafe extern "system" fn(isize, *mut u8, u32) -> i32;

            let create_file: libloading::Symbol<FnCreateFileW> = kernel32.get(b"CreateFileW\0").ok()?;
            let close_handle: libloading::Symbol<FnCloseHandle> = kernel32.get(b"CloseHandle\0").ok()?;
            let set_feature: libloading::Symbol<FnFeature> = hid.get(b"HidD_SetFeature\0").ok()?;
            let get_feature: libloading::Symbol<FnFeature> = hid.get(b"HidD_GetFeature\0").ok()?;

            let h = create_file(path.as_ptr(), 0, 3, ptr::null(), 3, 0, 0);
            if h == INVALID_HANDLE || h == 0 {
                *guard = None;
                return None;
            }

            let mut buf = [0u8; 91];
            buf[0] = 0x00;
            buf[1] = 0x00;
            buf[2] = 0x1F;
            buf[6] = args.len() as u8;
            buf[7] = cmd_class;
            buf[8] = cmd_id;
            for (i, &b) in args.iter().enumerate() {
                if 9 + i < 89 {
                    buf[9 + i] = b;
                }
            }
            let mut crc = 0u8;
            for b in &buf[3..=88] {
                crc ^= *b;
            }
            buf[89] = crc;

            let ok_s = set_feature(h, buf.as_mut_ptr(), 91) != 0;
            thread::sleep(Duration::from_millis(45));
            let mut resp = [0u8; 91];
            let ok_g = if ok_s {
                get_feature(h, resp.as_mut_ptr(), 91) != 0
            } else {
                false
            };

            close_handle(h);
            if ok_s && ok_g { Some(resp) } else { None }
        }
    }

    pub fn get_status(&self) -> RazerEcStatus {
        let mode_resp = self.send_command(0x0D, 0x82, &[0x00, 0x01, 0x00, 0x00]);
        let rpm_resp = self.send_command(0x0D, 0x81, &[0x00, 0x01, 0x00]);

        match mode_resp {
            Some(m) if m[1] == 0x02 => {
                let code = m[11];
                let manual = m[12] == 0x01;
                let rpm = match rpm_resp {
                    Some(r) if r[1] == 0x02 => (r[11] as u32) * 100,
                    _ => 0,
                };
                let name = match code {
                    0x00 => "Balanced (Medium)".to_string(),
                    0x01 => "Gaming (High)".to_string(),
                    0x02 => "Creator (High)".to_string(),
                    0x04 => "Custom (Synapse)".to_string(),
                    _ => format!("Mode 0x{:02X}", code),
                };
                RazerEcStatus {
                    connected: true,
                    power_mode_code: code,
                    power_mode_name: name,
                    is_manual_fan: manual,
                    fan_rpm: rpm,
                }
            }
            _ => RazerEcStatus {
                connected: false,
                power_mode_code: 0,
                power_mode_name: "Not Detected".to_string(),
                is_manual_fan: false,
                fan_rpm: 0,
            },
        }
    }

    pub fn set_manual_fan_rpm(&self, rpm: u32) -> Result<String, String> {
        let clamped = rpm.clamp(2500, 5300);
        let rpm_byte = (clamped / 100) as u8;
        let current = self.get_status();
        if !current.connected {
            return Err("Razer Blade EC HID interface not detected.".into());
        }

        // Preserve Synapse power_mode_code, flip ONLY fan_mode = 0x01 (Manual)
        let r_mode = self.send_command(0x0D, 0x02, &[0x00, 0x01, current.power_mode_code, 0x01]);
        let r_fan = self.send_command(0x0D, 0x01, &[0x00, 0x01, rpm_byte]);

        if let (Some(m), Some(f)) = (r_mode, r_fan) {
            if m[1] == 0x02 && f[1] == 0x02 {
                return Ok(format!(
                    "Fan locked to {} RPM (Preserved Synapse: {})",
                    (rpm_byte as u32) * 100,
                    current.power_mode_name
                ));
            }
        }
        Err("EC rejected fan speed command.".into())
    }

    pub fn set_auto_fan(&self) -> Result<String, String> {
        let current = self.get_status();
        if !current.connected {
            return Err("Razer Blade EC HID interface not detected.".into());
        }
        let r_mode = self.send_command(0x0D, 0x02, &[0x00, 0x01, current.power_mode_code, 0x00]);
        if let Some(m) = r_mode {
            if m[1] == 0x02 {
                return Ok(format!(
                    "Fan restored to AUTO (Preserved Synapse: {})",
                    current.power_mode_name
                ));
            }
        }
        Err("EC rejected auto fan command.".into())
    }
}
