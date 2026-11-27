//! Standby-list purge (what "Intelligent Standby List Cleaner" does), native.
//!
//! Unlike the old "EmptyWorkingSet on every process" approach, this does not
//! force running programs to page their memory back in; it only drops cached
//! file pages Windows is keeping "just in case", so a game that suddenly needs
//! RAM gets free pages instead of waiting for the cache to be repurposed.

use crate::util::wide;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
const MEMORY_PURGE_STANDBY_LIST: u32 = 4;

fn enable_privilege(name: &str) -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut luid = LUID { LowPart: 0, HighPart: 0 };
        let n = wide(name);
        let mut ok = LookupPrivilegeValueW(std::ptr::null(), n.as_ptr(), &mut luid) != 0;
        if ok {
            let mut tp: TOKEN_PRIVILEGES = std::mem::zeroed();
            tp.PrivilegeCount = 1;
            tp.Privileges[0].Luid = luid;
            tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
            ok = AdjustTokenPrivileges(token, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) != 0;
        }
        CloseHandle(token);
        ok
    }
}

#[repr(C)]
#[derive(Default)]
struct MemoryListInfo {
    zero: usize,
    free: usize,
    modified: usize,
    modified_no_write: usize,
    bad: usize,
    standby_by_priority: [usize; 8],
    repurposed_by_priority: [usize; 8],
    modified_pagefile: usize,
}

/// (standby cache MB, truly free MB). Needs SeProfileSingleProcessPrivilege.
pub fn standby_and_free_mb() -> Option<(u64, u64)> {
    enable_privilege("SeProfileSingleProcessPrivilege");
    unsafe {
        let lib = libloading::Library::new("ntdll.dll").ok()?;
        let q: libloading::Symbol<unsafe extern "system" fn(u32, *mut MemoryListInfo, u32, *mut u32) -> i32> =
            lib.get(b"NtQuerySystemInformation\0").ok()?;
        let mut info = MemoryListInfo::default();
        let mut ret = 0u32;
        if q(SYSTEM_MEMORY_LIST_INFORMATION, &mut info, std::mem::size_of::<MemoryListInfo>() as u32, &mut ret) != 0 {
            return None;
        }
        let page_mb = 4096.0 / (1024.0 * 1024.0);
        let standby: usize = info.standby_by_priority.iter().sum();
        Some(((standby as f64 * page_mb) as u64, ((info.free + info.zero) as f64 * page_mb) as u64))
    }
}

/// Returns MB of cached standby memory that was released to the free list.
pub fn purge_standby() -> Result<u64, String> {
    if !enable_privilege("SeProfileSingleProcessPrivilege") {
        return Err("Needs administrator rights".into());
    }
    let before = standby_and_free_mb().map(|s| s.0).unwrap_or(0);
    unsafe {
        let lib = libloading::Library::new("ntdll.dll").map_err(|e| e.to_string())?;
        let f: libloading::Symbol<unsafe extern "system" fn(u32, *mut u32, u32) -> i32> =
            lib.get(b"NtSetSystemInformation\0").map_err(|e| e.to_string())?;
        let mut cmd = MEMORY_PURGE_STANDBY_LIST;
        let st = f(SYSTEM_MEMORY_LIST_INFORMATION, &mut cmd, 4);
        if st != 0 {
            return Err(format!("NtSetSystemInformation failed (0x{:08X})", st as u32));
        }
    }
    let after = standby_and_free_mb().map(|s| s.0).unwrap_or(0);
    Ok(before.saturating_sub(after))
}
