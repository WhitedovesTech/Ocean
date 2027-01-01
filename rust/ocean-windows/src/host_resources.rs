//! Host memory, CPU times, and fixed-drive space via Win32.

use std::{ffi::OsString, os::windows::ffi::OsStringExt};

use windows_sys::Win32::{
    Foundation::FILETIME,
    Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    },
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};

const DRIVE_FIXED: u32 = 3;

#[derive(Debug, Clone, Copy)]
pub struct HostMemory {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct HostTimes {
    pub idle: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct HostDisk {
    pub mount: String,
    pub label: Option<String>,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

fn filetime_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

pub fn memory_status() -> Option<HostMemory> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is valid, zero-initialized, and `dwLength` matches its size.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then_some(HostMemory {
        total_bytes: status.ullTotalPhys,
        available_bytes: status.ullAvailPhys,
    })
}

pub fn system_times() -> Option<HostTimes> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all three pointers reference initialized writable `FILETIME` locals.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let idle = filetime_u64(idle);
    // On Windows, kernel time already includes idle time.
    let total = filetime_u64(kernel).saturating_add(filetime_u64(user));
    Some(HostTimes { idle, total })
}

pub fn fixed_drives() -> Vec<HostDisk> {
    // SAFETY: `GetLogicalDrives` takes no arguments and returns a drive bitmask.
    let mask = unsafe { GetLogicalDrives() };
    let mut disks = Vec::new();
    for index in 0..26u32 {
        if (mask & (1u32 << index)) == 0 {
            continue;
        }
        let letter = (b'A' + index as u8) as char;
        let mount = format!("{letter}:\\");
        let wide: Vec<u16> = mount.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 drive root path.
        if unsafe { GetDriveTypeW(wide.as_ptr()) } != DRIVE_FIXED {
            continue;
        }
        let mut free_available = 0u64;
        let mut total_bytes = 0u64;
        // SAFETY: `wide` is NUL-terminated and output pointers reference initialized locals.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_available,
                &mut total_bytes,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || total_bytes == 0 {
            continue;
        }
        let mut label_buf = [0u16; 261];
        // SAFETY: `wide` is NUL-terminated, `label_buf` is writable with matching element count.
        let label_ok = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                label_buf.as_mut_ptr(),
                label_buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        let label = if label_ok != 0 {
            let len = label_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(label_buf.len());
            let text = OsString::from_wide(&label_buf[..len])
                .to_string_lossy()
                .trim()
                .to_string();
            (!text.is_empty()).then_some(text)
        } else {
            None
        };
        disks.push(HostDisk {
            mount,
            label,
            free_bytes: free_available,
            total_bytes,
        });
    }
    disks
}
