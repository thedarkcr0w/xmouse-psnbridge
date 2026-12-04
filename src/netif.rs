//! Which networks this PC is on, so the search for consoles can be sent to each of them.
//!
//! A search sent to the "everyone" address 255.255.255.255 leaves through one network
//! connection only (the one Windows prefers). On a PC with several (Ethernet and Wi-Fi, a VPN,
//! virtual adapters for virtual machines) that is often not the one the console is on, and the
//! console never hears the question. Each network also has its own broadcast address (for
//! 192.168.1.x it is 192.168.1.255), and a packet to that address always leaves through the
//! right connection, so the search goes to every one of them as well.

use std::net::Ipv4Addr;

/// One IPv4 address of this PC and the size of the network it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalNet {
    pub addr: Ipv4Addr,
    /// How many leading bits of the address name the network (24 for a 255.255.255.0 mask).
    pub prefix: u8,
}

impl LocalNet {
    /// The address that reaches every device on this network. `None` for addresses that
    /// have no use in a search: this PC talking to itself, self-assigned addresses of a
    /// connection without a network behind it, and "networks" of one or two addresses
    /// (point-to-point links such as VPN tunnels have nobody to broadcast to).
    pub fn broadcast(&self) -> Option<Ipv4Addr> {
        if self.addr.is_loopback() || self.addr.is_link_local() || self.addr.is_unspecified() {
            return None;
        }
        if self.prefix == 0 || self.prefix > 30 {
            return None;
        }
        let mask = u32::MAX << (32 - u32::from(self.prefix));
        Some(Ipv4Addr::from(u32::from(self.addr) | !mask))
    }
}

/// The broadcast address of every network in `nets`, each once.
pub fn broadcasts(nets: &[LocalNet]) -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for b in nets.iter().filter_map(LocalNet::broadcast) {
        if !out.contains(&b) {
            out.push(b);
        }
    }
    out
}

/// This PC's IPv4 addresses on connections that are up. Empty if Windows won't say; the
/// search then still goes to 255.255.255.255 as before.
#[cfg(windows)]
pub fn local_networks() -> Vec<LocalNet> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const FLAGS: u32 =
        GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_FRIENDLY_NAME;

    let mut nets = Vec::new();
    // Windows says how much room it needs when the buffer is too small; the list can grow
    // between two calls, hence more than one try.
    let mut size: u32 = 16 * 1024;
    for _ in 0..4 {
        // u64 elements: the list holds pointers and must be aligned for them.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let head = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `head` points to `size` writable bytes (rounded up), suitably aligned.
        let rc = unsafe {
            GetAdaptersAddresses(u32::from(AF_INET), FLAGS, std::ptr::null(), head, &mut size)
        };
        if rc == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if rc != 0 {
            break;
        }
        // SAFETY: on success Windows filled `buf` with a linked list whose pointers all
        // point into `buf`, which is alive and unchanged until the end of this block.
        unsafe {
            let mut adapter = head.cast_const();
            while !adapter.is_null() && nets.len() < 64 {
                let a = &*adapter;
                if a.OperStatus == IfOperStatusUp {
                    let mut unicast = a.FirstUnicastAddress.cast_const();
                    while !unicast.is_null() && nets.len() < 64 {
                        let u = &*unicast;
                        let sa = u.Address.lpSockaddr;
                        if !sa.is_null()
                            && u.Address.iSockaddrLength as usize >= std::mem::size_of::<SOCKADDR_IN>()
                            && (*sa).sa_family == AF_INET
                        {
                            let v4 = &*sa.cast::<SOCKADDR_IN>();
                            // The address is stored in network order, i.e. as its four bytes.
                            let addr = Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes());
                            nets.push(LocalNet { addr, prefix: u.OnLinkPrefixLength });
                        }
                        unicast = u.Next.cast_const();
                    }
                }
                adapter = a.Next.cast_const();
            }
        }
        break;
    }
    nets
}

#[cfg(not(windows))]
pub fn local_networks() -> Vec<LocalNet> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(addr: [u8; 4], prefix: u8) -> LocalNet {
        LocalNet { addr: Ipv4Addr::from(addr), prefix }
    }

    #[test]
    fn every_real_network_gets_its_own_broadcast_address() {
        assert_eq!(net([192, 168, 1, 23], 24).broadcast(), Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(net([10, 0, 5, 9], 8).broadcast(), Some(Ipv4Addr::new(10, 255, 255, 255)));
        assert_eq!(net([172, 16, 9, 200], 20).broadcast(), Some(Ipv4Addr::new(172, 16, 15, 255)));
        assert_eq!(net([192, 168, 0, 2], 30).broadcast(), Some(Ipv4Addr::new(192, 168, 0, 3)));
    }

    #[test]
    fn addresses_without_a_network_behind_them_are_left_out() {
        assert_eq!(net([127, 0, 0, 1], 8).broadcast(), None, "this PC itself");
        assert_eq!(net([169, 254, 20, 7], 16).broadcast(), None, "self-assigned address");
        assert_eq!(net([0, 0, 0, 0], 0).broadcast(), None);
        assert_eq!(net([10, 8, 0, 2], 32).broadcast(), None, "a tunnel");
        assert_eq!(net([10, 8, 0, 2], 31).broadcast(), None);
        assert_eq!(net([10, 8, 0, 2], 0).broadcast(), None);
        assert_eq!(net([10, 8, 0, 2], 99).broadcast(), None, "nonsense from the system");
    }

    /// The PC from the bug reports: Ethernet to the router, plus a virtual adapter and a VPN.
    #[test]
    fn a_pc_with_several_connections_asks_on_each() {
        let nets = [
            net([172, 28, 112, 1], 20),  // virtual machines
            net([192, 168, 178, 20], 24), // the home network, where the console is
            net([192, 168, 178, 21], 24), // Wi-Fi on the same network
            net([10, 5, 0, 2], 32),       // VPN
            net([127, 0, 0, 1], 8),
        ];
        assert_eq!(
            broadcasts(&nets),
            [Ipv4Addr::new(172, 28, 127, 255), Ipv4Addr::new(192, 168, 178, 255)]
        );
        assert!(broadcasts(&[]).is_empty());
    }

    /// Whatever this machine has, asking must not crash and must give usable answers.
    #[test]
    fn asking_the_system_is_safe() {
        for n in local_networks() {
            assert!(n.prefix <= 32, "{n:?}");
        }
    }
}
