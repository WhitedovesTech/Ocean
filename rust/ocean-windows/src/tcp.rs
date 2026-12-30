//! The local TCP listeners, each with the process that owns it.

use std::io;

use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
    NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER},
    Networking::WinSock::{AF_INET, AF_INET6},
};

pub struct Listener {
    pub port: u16,
    pub pid: Option<u32>,
}

/// The kernel's listener table: a row count, then rows of 32-bit words.
fn table(family: u16) -> io::Result<Vec<u32>> {
    let mut size = 4096u32;
    for _ in 0..4 {
        let mut words = vec![0u32; (size as usize).div_ceil(4)];
        // SAFETY: words holds at least size bytes, and size is passed with it.
        let status = unsafe {
            GetExtendedTcpTable(
                words.as_mut_ptr().cast(),
                &mut size,
                0,
                u32::from(family),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == NO_ERROR {
            return Ok(words);
        }
        if status != ERROR_INSUFFICIENT_BUFFER {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    Err(io::Error::other("the listener table kept growing"))
}

/// Ports and addresses are kept in network byte order.
fn listener(port: u32, pid: u32) -> Option<Listener> {
    let [high, low, ..] = port.to_ne_bytes();
    let port = u16::from_be_bytes([high, low]);
    (port > 0).then(|| Listener {
        port,
        pid: (pid > 0).then_some(pid),
    })
}

/// Listeners on a loopback or wildcard address, IPv4 first.
pub fn local_listeners() -> io::Result<Vec<Listener>> {
    let mut found = Vec::new();
    // state, address, port, remote address, remote port, process
    let v4 = table(AF_INET)?;
    let count = v4.first().copied().unwrap_or(0) as usize;
    let (rows, _) = v4.get(1..).unwrap_or_default().as_chunks::<6>();
    for &[_, address, port, _, _, pid] in rows.iter().take(count) {
        if matches!(address.to_ne_bytes(), [0, 0, 0, 0] | [127, 0, 0, 1]) {
            found.extend(listener(port, pid));
        }
    }
    // address (4), scope, port, remote address (4), remote scope, remote port, state, process
    let v6 = table(AF_INET6)?;
    let count = v6.first().copied().unwrap_or(0) as usize;
    let (rows, _) = v6.get(1..).unwrap_or_default().as_chunks::<14>();
    for row in rows.iter().take(count) {
        let address: Vec<u8> = row[..4]
            .iter()
            .flat_map(|word| word.to_ne_bytes())
            .collect();
        if address[..15].iter().all(|byte| *byte == 0) && address[15] <= 1 {
            found.extend(listener(row[5], row[13]));
        }
    }
    Ok(found)
}
