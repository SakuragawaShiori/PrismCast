use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Serialize)]
pub struct AdapterReport {
    pub name: String,
    pub description: String,
    pub is_virtual_tun: bool,
    pub ipv4_addrs: Vec<Ipv4Addr>,
    pub global_ipv6_addrs: Vec<Ipv6Addr>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetworkProbeReport {
    pub adapters: Vec<AdapterReport>,
    pub has_public_ipv6: bool,
    pub tun_adapters_detected: Vec<String>,
    pub bypass_rules_snippet: String,
}

/// Check if an IPv6 address is globally routable (excludes loopback, link-local, ULA, documentation).
pub fn is_global_unicast_ipv6(addr: Ipv6Addr) -> bool {
    if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
        return false;
    }
    let seg0 = addr.segments()[0];
    // Exclude fe80::/10 (link-local), fc00::/7 (ULA), and 2001:db8::/32 (doc).
    if (seg0 & 0xffc0) == 0xfe80 || (seg0 & 0xfe00) == 0xfc00 {
        return false;
    }
    if seg0 == 0x2001 && addr.segments()[1] == 0x0db8 {
        return false;
    }
    // Global unicast space is 2000::/3.
    (seg0 & 0xe000) == 0x2000
}

/// Heuristic detection for Clash / Mihomo / sing-box / Meta TUN adapters.
pub fn looks_like_tun(name: &str, description: &str) -> bool {
    let hay = format!("{} {}", name, description).to_ascii_lowercase();
    ["meta", "mihomo", "clash", "wintun", "sing-box", "singbox", "tun"]
        .iter()
        .any(|k| hay.contains(k))
}

/// Generate a copy-ready Clash / Mihomo direct-bypass rule snippet.
pub fn generate_bypass_rules(exe_name: &str) -> String {
    format!(
        "# Add above MATCH/FINAL rules in Clash / Mihomo so IPv6 & UDP NAT punch bypass TUN\n\
         - PROCESS-NAME,{exe_name},DIRECT\n\
         - IP-CIDR6,2400::/12,DIRECT,no-resolve\n"
    )
}

pub fn probe_network() -> NetworkProbeReport {
    let adapters = platform::enumerate_adapters();
    let has_public_ipv6 = adapters.iter().any(|a| {
        !a.is_virtual_tun && !a.global_ipv6_addrs.is_empty()
    });
    let tun_adapters_detected: Vec<String> = adapters
        .iter()
        .filter(|a| a.is_virtual_tun)
        .map(|a| format!("{} ({})", a.name, a.description))
        .collect();

    NetworkProbeReport {
        adapters,
        has_public_ipv6,
        tun_adapters_detected,
        bypass_rules_snippet: generate_bypass_rules("prismcast.exe"),
    }
}

pub fn is_private_or_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => !is_global_unicast_ipv6(v6),
    }
}

#[cfg(windows)]
mod platform {
    use super::{is_global_unicast_ipv6, looks_like_tun, AdapterReport};
    use std::ffi::OsString;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_PREFIX, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        OsString::from_wide(slice).to_string_lossy().into_owned()
    }

    pub fn enumerate_adapters() -> Vec<AdapterReport> {
        let mut result = Vec::new();
        let mut buf_len: u32 = 32 * 1024;
        let mut buf = vec![0u8; buf_len as usize];

        let mut ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                GAA_FLAG_INCLUDE_PREFIX,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut buf_len,
            )
        };

        if ret == ERROR_BUFFER_OVERFLOW {
            buf.resize(buf_len as usize, 0);
            ret = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC as u32,
                    GAA_FLAG_INCLUDE_PREFIX,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                    &mut buf_len,
                )
            };
        }

        if ret != NO_ERROR {
            return result;
        }

        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        unsafe {
            while !cur.is_null() {
                let adapter = &*cur;
                if adapter.OperStatus == IfOperStatusUp {
                    let name = wide_ptr_to_string(adapter.FriendlyName);
                    let description = wide_ptr_to_string(adapter.Description);
                    let mut ipv4_addrs = Vec::new();
                    let mut global_ipv6_addrs = Vec::new();

                    let mut uni = adapter.FirstUnicastAddress;
                    while !uni.is_null() {
                        let sa = (*uni).Address.lpSockaddr;
                        if !sa.is_null() {
                            match (*sa).sa_family {
                                AF_INET => {
                                    let sin = &*(sa as *const SOCKADDR_IN);
                                    let octets = sin.sin_addr.S_un.S_addr.to_ne_bytes();
                                    let ip = Ipv4Addr::from(octets);
                                    if !ip.is_loopback() && !ip.is_link_local() {
                                        ipv4_addrs.push(ip);
                                    }
                                }
                                AF_INET6 => {
                                    let sin6 = &*(sa as *const SOCKADDR_IN6);
                                    let ip = Ipv6Addr::from(sin6.sin6_addr.u.Byte);
                                    if is_global_unicast_ipv6(ip) {
                                        global_ipv6_addrs.push(ip);
                                    }
                                }
                                _ => {}
                            }
                        }
                        uni = (*uni).Next;
                    }

                    result.push(AdapterReport {
                        is_virtual_tun: looks_like_tun(&name, &description),
                        name,
                        description,
                        ipv4_addrs,
                        global_ipv6_addrs,
                    });
                }
                cur = adapter.Next;
            }
        }
        result
    }
}

#[cfg(not(windows))]
mod platform {
    use super::AdapterReport;
    pub fn enumerate_adapters() -> Vec<AdapterReport> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_ipv6_classification() {
        assert!(is_global_unicast_ipv6(
            "240e:0:1234:5678::1".parse().unwrap()
        ));
        assert!(!is_global_unicast_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fdfe:dcba:9876::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn tun_detection_matches_mihomo_meta() {
        assert!(looks_like_tun("Meta", "Meta Tunnel"));
        assert!(looks_like_tun("Mihomo", "Wintun Userspace Tunnel"));
        assert!(!looks_like_tun("以太网", "Realtek Gaming 2.5GbE Family Controller"));
    }

    #[test]
    fn bypass_rules_include_process_name() {
        let s = generate_bypass_rules("prismcast.exe");
        assert!(s.contains("PROCESS-NAME,prismcast.exe,DIRECT"));
    }
}
