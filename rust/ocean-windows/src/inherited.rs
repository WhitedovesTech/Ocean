//! Pipes a parent hands over beyond standard input, output and error. Node and
//! Electron pass them as the C runtime's file numbers, in the start-up block.

use std::{
    collections::BTreeSet,
    fs::File,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle},
    sync::Mutex,
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
    System::Threading::{GetStartupInfoW, STARTUPINFOW},
};

/// The C runtime's mark for an open file number.
const OPEN: u8 = 0x01;

/// The handle file number `number` had at start. The block is a count, that
/// many flag bytes and then that many handles.
fn handle_at(block: &[u8], number: usize) -> Option<HANDLE> {
    const COUNT: usize = size_of::<i32>();
    const POINTER: usize = size_of::<usize>();
    let count = usize::try_from(i32::from_le_bytes(block.get(..COUNT)?.try_into().ok()?)).ok()?;
    if number >= count || block.get(COUNT + number)? & OPEN == 0 {
        return None;
    }
    let at = COUNT
        .checked_add(count)?
        .checked_add(number.checked_mul(POINTER)?)?;
    let bytes: [u8; POINTER] = block.get(at..at.checked_add(POINTER)?)?.try_into().ok()?;
    Some(usize::from_le_bytes(bytes) as HANDLE)
}

/// Takes over file number `number` as this process was started with it, and
/// keeps it from the programs this one starts. `None` if nothing was passed.
/// Call once for a number: the file owns the handle.
pub fn inherited_file(number: usize) -> io::Result<Option<File>> {
    // SAFETY: the structure is plain data that the call fills in.
    let mut start: STARTUPINFOW = unsafe { std::mem::zeroed() };
    // SAFETY: start is a writable structure of the size the call expects.
    unsafe { GetStartupInfoW(&mut start) };
    if start.lpReserved2.is_null() {
        return Ok(None);
    }
    // SAFETY: Windows keeps the block, of the length it names, for the life of
    // the process.
    let block =
        unsafe { std::slice::from_raw_parts(start.lpReserved2, usize::from(start.cbReserved2)) };
    let Some(handle) = handle_at(block, number) else {
        return Ok(None);
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Ok(None);
    }
    static CLAIMED: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
    if !CLAIMED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(number)
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "inherited file descriptor already claimed",
        ));
    }
    // SAFETY: the parent passed this handle to this process, which owns it.
    let file = unsafe { File::from_raw_handle(handle) };
    // SAFETY: the handle is open; only its inheritance flag changes.
    if unsafe { SetHandleInformation(file.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(file))
}

#[cfg(test)]
mod tests {
    use super::{OPEN, handle_at};

    #[test]
    fn a_handle_is_read_only_from_inside_the_block() {
        let mut block = 3i32.to_le_bytes().to_vec();
        block.extend([OPEN, 0, OPEN]);
        for handle in [7usize, 8, 9] {
            block.extend(handle.to_le_bytes());
        }
        assert_eq!(handle_at(&block, 0).map(|h| h as usize), Some(7));
        assert_eq!(handle_at(&block, 1), None);
        assert_eq!(handle_at(&block, 2).map(|h| h as usize), Some(9));
        assert_eq!(handle_at(&block, 3), None);
        assert_eq!(handle_at(&block[..block.len() - 1], 2), None);
        assert_eq!(handle_at(&u32::MAX.to_le_bytes(), 0), None);
    }
}
