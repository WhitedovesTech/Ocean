//! The network adapters that are up, as Node's `os.networkInterfaces` lists
//! them: name, hardware address and addresses.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6},
};

pub struct Adapter {
    /// The name the user sees, such as `Ethernet`.
    pub name: String,
    pub mac: Vec<u8>,
    pub loopback: bool,
    pub addresses: Vec<IpAddr>,
}

pub fn adapters() -> io::Result<Vec<Adapter>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..4 {
        // Words, so that the records are aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer holds at least size bytes, and size is passed with it.
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                first,
                &mut size,
            )
        };
        match status {
            NO_ERROR => {
                // SAFETY: the call filled the buffer with a list that starts here,
                // and the buffer lives until the list has been copied out.
                return Ok(unsafe { read(first) });
            }
            ERROR_NO_DATA => return Ok(Vec::new()),
            ERROR_BUFFER_OVERFLOW => {}
            other => return Err(io::Error::from_raw_os_error(other as i32)),
        }
    }
    Err(io::Error::other("the adapter list kept growing"))
}

/// # Safety
/// `next` starts a list `GetAdaptersAddresses` wrote, still in memory.
unsafe fn read(mut next: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Adapter> {
    let mut found = Vec::new();
    // SAFETY: each pointer is null or names a record of the same buffer.
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.OperStatus != IfOperStatusUp {
            continue;
        }
        let mut addresses = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        // SAFETY: as above, for the adapter's addresses.
        while let Some(entry) = unsafe { unicast.as_ref() } {
            unicast = entry.Next;
            // SAFETY: the address points into the buffer and starts with its family.
            addresses.extend(unsafe { address(entry.Address.lpSockaddr.cast()) });
        }
        let length = (adapter.PhysicalAddressLength as usize).min(adapter.PhysicalAddress.len());
        found.push(Adapter {
            // SAFETY: a name the call wrote, ended by a zero.
            name: unsafe { text(adapter.FriendlyName) },
            mac: adapter.PhysicalAddress[..length].to_vec(),
            loopback: adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
            addresses,
        });
    }
    found
}

/// # Safety
/// `socket` is null or names a socket address of the family it starts with.
unsafe fn address(socket: *const u16) -> Option<IpAddr> {
    // SAFETY: the family is the first word of every socket address.
    let family = *unsafe { socket.as_ref() }?;
    if family == AF_INET {
        // SAFETY: the family says this is an IPv4 address.
        let v4 = unsafe { &*socket.cast::<SOCKADDR_IN>() };
        // SAFETY: every form of the union is the same four bytes.
        let bytes = unsafe { v4.sin_addr.S_un.S_addr }.to_ne_bytes();
        return Some(IpAddr::V4(Ipv4Addr::from(bytes)));
    }
    if family == AF_INET6 {
        // SAFETY: the family says this is an IPv6 address.
        let v6 = unsafe { &*socket.cast::<SOCKADDR_IN6>() };
        // SAFETY: every form of the union is the same sixteen bytes.
        let bytes = unsafe { v6.sin6_addr.u.Byte };
        return Some(IpAddr::V6(Ipv6Addr::from(bytes)));
    }
    None
}

/// # Safety
/// `start` is null or a zero-ended UTF-16 text.
unsafe fn text(start: *const u16) -> String {
    if start.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: the text ends with a zero, which stops the walk.
    while unsafe { *start.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: these are the units before the zero.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(start, length) })
}
