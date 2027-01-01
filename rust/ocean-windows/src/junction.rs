//! Win32 NTFS directory junction creation and reparse-point detection without
//! invoking `cmd.exe`, so folder names containing `&`, `^`, `%`, `!`, `"`, or
//! spaces are handled literally.

use std::{
    ffi::{OsStr, c_void},
    fs, io,
    os::windows::{
        ffi::OsStrExt,
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    },
    System::IO::DeviceIoControl,
};

const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const REPARSE_HEADER_SIZE: usize = 8;
const MOUNT_POINT_HEADER_SIZE: usize = 8;

/// A NUL-terminated UTF-16 path. Embedded NULs are refused so Windows never
/// truncates the path silently.
fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = s.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL",
        ));
    }
    units.push(0);
    Ok(units)
}

/// Returns `true` when `path` is a Windows reparse point (symbolic link, NTFS
/// junction, or other reparse point), without following it.
pub fn is_reparse_point(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        .unwrap_or(false)
}

/// Strips a Windows verbatim prefix (`\\?\`) so mount-point targets use the
/// standard `\??\C:\...` object manager format expected by NTFS.
fn strip_verbatim_for_mount_point(target: &Path) -> Vec<u16> {
    let units: Vec<u16> = target.as_os_str().encode_wide().collect();
    let prefix: Vec<u16> = OsStr::new(r"\\?\").encode_wide().collect();
    if units.starts_with(&prefix) {
        units[prefix.len()..].to_vec()
    } else {
        units
    }
}

/// Creates an NTFS directory junction at `link` pointing to `target`, directly
/// through Win32 `DeviceIoControl(FSCTL_SET_REPARSE_POINT)` (no `cmd.exe`).
pub fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
    let absolute = std::path::absolute(target)?;
    let link_wide = wide(link.as_os_str())?;
    let mut print_name = strip_verbatim_for_mount_point(&absolute);
    if print_name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path contains a NUL",
        ));
    }
    // NTFS mount-point targets require the `\??\` NT object namespace prefix.
    let mut substitute_name: Vec<u16> = OsStr::new(r"\??\").encode_wide().collect();
    substitute_name.extend_from_slice(&print_name);
    // Reject paths exceeding the u16 byte-length limit of REPARSE_DATA_BUFFER.
    let sub_bytes = substitute_name
        .len()
        .checked_mul(2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target path too long"))?;
    let print_bytes = print_name
        .len()
        .checked_mul(2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target path too long"))?;
    let data_length = MOUNT_POINT_HEADER_SIZE
        .checked_add(sub_bytes)
        .and_then(|n| n.checked_add(2))
        .and_then(|n| n.checked_add(print_bytes))
        .and_then(|n| n.checked_add(2))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target path too long"))?;
    if data_length > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path exceeds NTFS junction limit",
        ));
    }

    // Build REPARSE_DATA_BUFFER for IO_REPARSE_TAG_MOUNT_POINT.
    let mut buffer = Vec::with_capacity(REPARSE_HEADER_SIZE + data_length);
    buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buffer.extend_from_slice(&(data_length as u16).to_le_bytes());
    buffer.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buffer.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buffer.extend_from_slice(&(sub_bytes as u16).to_le_bytes());
    let print_offset = (sub_bytes + 2) as u16;
    buffer.extend_from_slice(&print_offset.to_le_bytes());
    buffer.extend_from_slice(&(print_bytes as u16).to_le_bytes());
    for unit in substitute_name {
        buffer.extend_from_slice(&unit.to_le_bytes());
    }
    buffer.extend_from_slice(&0u16.to_le_bytes());
    print_name.push(0);
    for unit in print_name {
        buffer.extend_from_slice(&unit.to_le_bytes());
    }

    // SAFETY: link_wide is NUL-terminated and live for the duration of the call.
    if unsafe { CreateDirectoryW(link_wide.as_ptr(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }

    let result = (|| -> io::Result<()> {
        // SAFETY: link_wide is NUL-terminated; flags open the directory itself without following reparse points.
        let raw = unsafe {
            CreateFileW(
                link_wide.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a unique handle owned by this scope.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut returned = 0u32;
        // SAFETY: handle is valid, buffer contains a complete properly sized REPARSE_DATA_BUFFER,
        // and returned points to writable stack storage.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr().cast::<c_void>(),
                buffer.len() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_dir(link);
    }
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn junction_handles_cmd_metacharacters_and_spaces() -> io::Result<()> {
        let base = std::env::temp_dir().join(format!("ocean-junc-{}", std::process::id()));
        let target = base.join("a & b ^ c %PATH% !VAR! spaces");
        let link = base.join("link & ^ %PATH% !x! dir");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&target)?;
        fs::write(target.join("keep.txt"), b"ok")?;

        create_junction(&link, &target)?;
        assert!(is_reparse_point(&link));
        assert_eq!(fs::read(link.join("keep.txt"))?, b"ok");

        // Removing the junction leaves the target directory and its file intact.
        fs::remove_dir(&link)?;
        assert!(!link.exists());
        assert_eq!(fs::read(target.join("keep.txt"))?, b"ok");
        fs::remove_dir_all(&base)?;
        Ok(())
    }
}
