// Copyright (c) 2026 Sprite Tong <spritetong@gmail.com>
// SPDX-License-Identifier: MPL-2.0
// rdns is licensed under the Mozilla Public License Version 2.0.

//! Local network interface IP reader and intelligent address filter.

use crate::error::IpFetchError;
use ifaddrsx::{AddrFlags, DadState, IfAddr, Interface, get_interfaces};
pub use ifaddrsx::{Ipv4AddrExt, Ipv6AddrExt};
use regex::Regex;
use std::cmp::Ordering;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

struct Ipv6Candidate {
    ip: Ipv6Addr,
    is_temporary: bool,
    preferred_lifetime: Option<u32>,
    valid_lifetime: Option<u32>,
}

pub struct InterfaceIpFetcher {
    v4_interface_pattern: String,
    v4_interface_regex: Regex,
    v6_interface_pattern: String,
    v6_interface_regex: Regex,
    v6_prefix: Option<String>,
    v6_regex: Option<Regex>,
    prefer_slaac: bool,
    allow_private_v4: bool,
    allow_private_v6: bool,
}

impl InterfaceIpFetcher {
    pub fn try_new(
        v4_interface_pattern: Option<String>,
        v6_interface_pattern: Option<String>,
        v6_prefix: Option<String>,
        v6_regex: Option<String>,
        prefer_slaac: bool,
        allow_private_v4: bool,
        allow_private_v6: bool,
    ) -> Result<Self, IpFetchError> {
        let v4_str = v4_interface_pattern.unwrap_or_else(|| ".*".to_string());
        let v4_reg = Regex::new(&v4_str).map_err(|e| IpFetchError::InterfaceNotFound {
            name: format!("Invalid interface pattern '{}': {}", v4_str, e),
        })?;

        let v6_str = v6_interface_pattern.unwrap_or_else(|| ".*".to_string());
        let v6_reg = Regex::new(&v6_str).map_err(|e| IpFetchError::InterfaceNotFound {
            name: format!("Invalid interface pattern '{}': {}", v6_str, e),
        })?;

        let v6_filter_regex = if let Some(ref r) = v6_regex {
            Some(Regex::new(r).map_err(|e| IpFetchError::InterfaceNotFound {
                name: format!("Invalid ipv6_regex '{}': {}", r, e),
            })?)
        } else {
            None
        };

        Ok(Self {
            v4_interface_pattern: v4_str,
            v4_interface_regex: v4_reg,
            v6_interface_pattern: v6_str,
            v6_interface_regex: v6_reg,
            v6_prefix,
            v6_regex: v6_filter_regex,
            prefer_slaac,
            allow_private_v4,
            allow_private_v6,
        })
    }

    pub fn new(
        v4_interface_pattern: Option<String>,
        v6_interface_pattern: Option<String>,
        v6_prefix: Option<String>,
        v6_regex: Option<String>,
        prefer_slaac: bool,
        allow_private_v4: bool,
        allow_private_v6: bool,
    ) -> Self {
        Self::try_new(
            v4_interface_pattern,
            v6_interface_pattern,
            v6_prefix,
            v6_regex,
            prefer_slaac,
            allow_private_v4,
            allow_private_v6,
        )
        .unwrap_or_else(|e| {
            tracing::error!("Invalid interface regex pattern: {}", e);
            Self {
                v4_interface_pattern: ".*".to_string(),
                v4_interface_regex: Regex::new(".*").expect("valid regex"),
                v6_interface_pattern: ".*".to_string(),
                v6_interface_regex: Regex::new(".*").expect("valid regex"),
                v6_prefix: None,
                v6_regex: None,
                prefer_slaac,
                allow_private_v4,
                allow_private_v6,
            }
        })
    }

    pub fn fetch_ipv4(&self) -> Result<Ipv4Addr, IpFetchError> {
        let interfaces = get_interfaces(true).map_err(IpFetchError::Io)?;
        self.select_ipv4_from_interfaces(&interfaces)
    }

    fn select_ipv4_from_interfaces(
        &self,
        interfaces: &[Interface],
    ) -> Result<Ipv4Addr, IpFetchError> {
        let mut matched_interface = false;
        let mut candidates: Vec<(Ipv4Addr, Option<u32>, Option<u32>)> = Vec::new();

        for iface in interfaces {
            if self.v4_interface_regex.is_match(&iface.name)
                || self.v4_interface_regex.is_match(iface.friendly_name())
            {
                matched_interface = true;
                for addr in &iface.ips {
                    let ip = match addr.ip() {
                        IpAddr::V4(v4) => v4,
                        _ => continue,
                    };

                    if ip.is_loopback() {
                        continue;
                    }
                    if !self.allow_private_v4
                        && (ip.is_private() || ip.is_link_local() || ip.is_cgnat())
                    {
                        continue;
                    }
                    if !is_preferred_ipv6_entry(addr) {
                        tracing::debug!(
                            "[{}] Skipping non-preferred IPv4 address {} (flags: {:?}, dad: {:?})",
                            iface.name,
                            ip,
                            addr.flags,
                            addr.dad_state
                        );
                        continue;
                    }

                    candidates.push((ip, addr.preferred_lifetime, addr.valid_lifetime));
                }
            }
        }

        if !matched_interface {
            return Err(IpFetchError::InterfaceNotFound {
                name: self.v4_interface_pattern.clone(),
            });
        }

        candidates.sort_by(|a, b| compare_lifetimes_desc(a.1, a.2, b.1, b.2));

        candidates
            .first()
            .map(|(ip, _, _)| *ip)
            .ok_or_else(|| IpFetchError::NoPublicIpFound {
                name: self.v4_interface_pattern.clone(),
            })
    }

    pub fn fetch_ipv6(&self) -> Result<Ipv6Addr, IpFetchError> {
        let interfaces = get_interfaces(true).map_err(IpFetchError::Io)?;
        self.select_ipv6_from_interfaces(&interfaces)
    }

    fn select_ipv6_from_interfaces(
        &self,
        interfaces: &[Interface],
    ) -> Result<Ipv6Addr, IpFetchError> {
        let mut matched_interface = false;
        let mut candidates = Vec::new();

        for iface in interfaces {
            if self.v6_interface_regex.is_match(&iface.name)
                || self.v6_interface_regex.is_match(iface.friendly_name())
            {
                matched_interface = true;
                for addr in &iface.ips {
                    let ip = match addr.ip() {
                        IpAddr::V6(v6) => v6,
                        _ => continue,
                    };

                    if ip.is_loopback() || ip.is_multicast() {
                        continue;
                    }

                    // 1. Status check: precisely filter out deprecated, tentative (in DAD), or duplicate addresses
                    if !is_preferred_ipv6_entry(addr) {
                        tracing::debug!(
                            "[{}] Skipping non-preferred IPv6 address {} (flags: {:?}, dad: {:?})",
                            iface.name,
                            ip,
                            addr.flags,
                            addr.dad_state
                        );
                        continue;
                    }

                    // 2. Base range: filter link-local (fe80::/10)
                    if ip.is_link_local_ipv6() {
                        continue;
                    }

                    // 3. Base range: only global unicast (2000::/3) unless allow_private_v6 is explicitly enabled
                    if !self.allow_private_v6 && !ip.is_global_unicast_ipv6() {
                        continue;
                    }

                    // 4. Prefix filter if specified
                    if let Some(ref prefix) = self.v6_prefix {
                        let ip_str = ip.to_string();
                        if !ip_str.starts_with(prefix) {
                            continue;
                        }
                    }

                    // 5. Regex filter if specified
                    if let Some(ref reg) = self.v6_regex {
                        let ip_str = ip.to_string();
                        if !reg.is_match(&ip_str) {
                            continue;
                        }
                    }

                    candidates.push(Ipv6Candidate {
                        ip,
                        is_temporary: addr.is_temporary(),
                        preferred_lifetime: addr.preferred_lifetime,
                        valid_lifetime: addr.valid_lifetime,
                    });
                }
            }
        }

        if !matched_interface {
            return Err(IpFetchError::InterfaceNotFound {
                name: self.v6_interface_pattern.clone(),
            });
        }

        if candidates.is_empty() {
            return Err(IpFetchError::NoPublicIpFound {
                name: self.v6_interface_pattern.clone(),
            });
        }

        // Prefer newer addresses (longer remaining preferred_lifetime, then valid_lifetime)
        // when multiple prefixes are active simultaneously (e.g., after a router reboot).
        candidates.sort_by(|a, b| {
            compare_lifetimes_desc(
                a.preferred_lifetime,
                a.valid_lifetime,
                b.preferred_lifetime,
                b.valid_lifetime,
            )
        });

        // 1. Prioritize SLAAC (EUI-64) address if prefer_slaac is enabled
        if self.prefer_slaac
            && let Some(slaac) = candidates.iter().find(|c| c.ip.is_eui64_slaac())
        {
            return Ok(slaac.ip);
        }

        // 2. Prioritize stable (non-temporary) IPv6 addresses (D4)
        if let Some(stable) = candidates
            .iter()
            .find(|c| !c.is_temporary && !c.ip.is_rfc4941_temporary())
        {
            return Ok(stable.ip);
        }

        // 3. Fallback to OS-reported non-temporary address (e.g., Windows Link / RFC 7217)
        if let Some(non_temp) = candidates.iter().find(|c| !c.is_temporary) {
            return Ok(non_temp.ip);
        }

        // 4. Fallback to temporary address if no stable address is available
        tracing::warn!(
            "[{}] Only RFC 4941 temporary IPv6 address found, using as fallback",
            self.v6_interface_pattern
        );
        Ok(candidates[0].ip)
    }
}

#[inline]
fn compare_lifetimes_desc(
    a_pref: Option<u32>,
    a_valid: Option<u32>,
    b_pref: Option<u32>,
    b_valid: Option<u32>,
) -> Ordering {
    b_pref.cmp(&a_pref).then_with(|| b_valid.cmp(&a_valid))
}

/// Determine whether an interface IPv6 address entry is valid and preferred for outbound DDNS.
///
/// Accurately filters out:
/// - Deprecated addresses (`IFA_F_DEPRECATED`, `0x20`): occurs when router/ISP prefix ages out (preferred_lft == 0)
/// - Tentative addresses (`IFA_F_TENTATIVE`, `0x40`): in DAD (Duplicate Address Detection) phase
/// - Duplicate/failed addresses (`IFA_F_DADFAILED`, `0x08`): address collision detected by DAD
#[inline]
pub fn is_preferred_ipv6_entry(addr: &IfAddr) -> bool {
    !addr.flags.contains(AddrFlags::DEPRECATED)
        && !addr.flags.contains(AddrFlags::TENTATIVE)
        && !addr.flags.contains(AddrFlags::DUPLICATE)
        && addr.dad_state != DadState::Deprecated
        && addr.dad_state != DadState::Tentative
        && addr.dad_state != DadState::Duplicate
        && addr.preferred_lifetime.is_none_or(|lft| lft > 0)
        && addr.valid_lifetime.is_none_or(|lft| lft > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_print_all_interfaces() {
        if let Ok(interfaces) = ifaddrsx::get_interfaces(false) {
            for iface in interfaces {
                println!(
                    "IFACE: '{}' (friendly: '{}', is_up: {}, mac: {:?}), IPs: {:?}",
                    iface.name,
                    iface.friendly_name(),
                    iface.is_up(),
                    iface.mac_addr,
                    iface.ips
                );
            }
        }
    }

    #[test]
    fn test_is_eui64_slaac() {
        let slaac: Ipv6Addr = "240e:3a1:ec9:e531:dabb:c1ff:fe67:6221".parse().unwrap();
        assert!(slaac.is_eui64_slaac());

        let dhcp: Ipv6Addr = "240e:3a1:ec9:e531::737".parse().unwrap();
        assert!(!dhcp.is_eui64_slaac());

        let loopback: Ipv6Addr = "::1".parse().unwrap();
        assert!(!loopback.is_eui64_slaac());
    }

    #[test]
    fn test_is_rfc4941_temporary() {
        // SLAAC EUI-64 is stable, NOT temporary
        let slaac: Ipv6Addr = "240e:3a1:ec9:e531:dabb:c1ff:fe67:6221".parse().unwrap();
        assert!(!slaac.is_rfc4941_temporary());

        // DHCPv6 / static low suffix is stable, NOT temporary
        let dhcp: Ipv6Addr = "240e:3a1:ec9:e531::737".parse().unwrap();
        assert!(!dhcp.is_rfc4941_temporary());

        let static_ip: Ipv6Addr = "240e:3a1:ec9:e531::1".parse().unwrap();
        assert!(!static_ip.is_rfc4941_temporary());

        // RFC 4941 privacy temporary address: randomized 64-bit IID with u-bit=0
        // e.g. 0xe852 (1110 1000, bit 1 is 0)
        let temp_ip: Ipv6Addr = "240e:3a1:ec9:e531:e852:6a12:b37e:8914".parse().unwrap();
        assert!(temp_ip.is_rfc4941_temporary());
    }

    #[test]
    fn test_is_cgnat() {
        let cgnat_ip: Ipv4Addr = "100.64.0.1".parse().unwrap();
        assert!(cgnat_ip.is_cgnat());

        let public_ip: Ipv4Addr = "8.8.8.8".parse().unwrap();
        assert!(!public_ip.is_cgnat());

        let private_ip: Ipv4Addr = "192.168.1.1".parse().unwrap();
        assert!(!private_ip.is_cgnat());
    }

    #[test]
    fn test_eui64_mac_roundtrip() {
        let slaac: Ipv6Addr = "240e:3a1:ec9:e531:dabb:c1ff:fe67:6221".parse().unwrap();
        let mac = slaac.mac_from_eui64_slaac();
        assert!(mac.is_some());
        let mac = mac.unwrap();

        let prefix: Ipv6Addr = "240e:3a1:ec9:e531::".parse().unwrap();
        let synthesized = Ipv6Addr::from_mac_slaac(&prefix, &mac);
        assert_eq!(synthesized, slaac);
    }

    #[test]
    fn test_is_preferred_ipv6_entry() {
        use ifaddrsx::{AddrFlags, DadState, IfAddr, IpNetwork};

        let net: IpNetwork = "240e:3a1:ec9:e531:dabb:c1ff:fe67:6221/64".parse().unwrap();

        // 1. Normal preferred address
        let mut addr = IfAddr::new(net);
        assert!(is_preferred_ipv6_entry(&addr));

        // 2. Deprecated flag (0x20)
        addr.flags = AddrFlags::DEPRECATED;
        addr.dad_state = DadState::Deprecated;
        assert!(!is_preferred_ipv6_entry(&addr));

        // 3. Tentative flag (0x40) - DAD in progress
        addr.flags = AddrFlags::TENTATIVE;
        addr.dad_state = DadState::Tentative;
        assert!(!is_preferred_ipv6_entry(&addr));

        // 4. Duplicate flag (0x08) - DAD failed
        addr.flags = AddrFlags::DUPLICATE;
        addr.dad_state = DadState::Duplicate;
        assert!(!is_preferred_ipv6_entry(&addr));

        // 5. Preferred lifetime == 0 (expired/deprecated)
        addr.flags = AddrFlags::PREFERRED;
        addr.dad_state = DadState::Preferred;
        addr.preferred_lifetime = Some(0);
        assert!(!is_preferred_ipv6_entry(&addr));

        // 6. Preferred lifetime > 0
        addr.preferred_lifetime = Some(3600);
        assert!(is_preferred_ipv6_entry(&addr));

        // 7. Preferred lifetime None (unspecified/infinite)
        addr.preferred_lifetime = None;
        assert!(is_preferred_ipv6_entry(&addr));

        // 8. Valid lifetime == 0 (expired)
        addr.valid_lifetime = Some(0);
        assert!(!is_preferred_ipv6_entry(&addr));
    }

    #[test]
    fn test_select_ipv6_prefers_longer_lifetime() {
        use ifaddrsx::{AddrFlags, DadState, IfAddr, Interface, IpNetwork};

        let mut old_link = IfAddr::new(
            "2409:8a20:893:9410:e1b2:bae0:b7e2:8f99/64"
                .parse::<IpNetwork>()
                .unwrap(),
        );
        old_link.flags = AddrFlags::PREFERRED;
        old_link.dad_state = DadState::Preferred;
        old_link.preferred_lifetime = Some(2052);
        old_link.valid_lifetime = Some(4752);

        let mut old_temp = IfAddr::new(
            "2409:8a20:893:9410:b81c:f53d:5993:d3d/64"
                .parse::<IpNetwork>()
                .unwrap(),
        );
        old_temp.flags = AddrFlags::PREFERRED | AddrFlags::TEMPORARY;
        old_temp.dad_state = DadState::Preferred;
        old_temp.preferred_lifetime = Some(2052);
        old_temp.valid_lifetime = Some(4752);

        let mut new_link = IfAddr::new(
            "2409:8a20:890:35d0:d8c1:5a87:b53:6219/64"
                .parse::<IpNetwork>()
                .unwrap(),
        );
        new_link.flags = AddrFlags::PREFERRED;
        new_link.dad_state = DadState::Preferred;
        new_link.preferred_lifetime = Some(2663);
        new_link.valid_lifetime = Some(5363);

        let mut new_temp = IfAddr::new(
            "2409:8a20:890:35d0:b81c:f53d:5993:d3d/64"
                .parse::<IpNetwork>()
                .unwrap(),
        );
        new_temp.flags = AddrFlags::PREFERRED | AddrFlags::TEMPORARY;
        new_temp.dad_state = DadState::Preferred;
        new_temp.preferred_lifetime = Some(2663);
        new_temp.valid_lifetime = Some(5363);

        let mut iface = Interface::default();
        iface.name = "Local".to_string();
        iface.ips = vec![old_link, old_temp, new_link, new_temp];

        let fetcher = InterfaceIpFetcher::new(
            None,
            Some("Local".to_string()),
            None,
            None,
            false,
            false,
            false,
        );
        let selected = fetcher.select_ipv6_from_interfaces(&[iface]).unwrap();
        assert_eq!(
            selected,
            "2409:8a20:890:35d0:d8c1:5a87:b53:6219"
                .parse::<Ipv6Addr>()
                .unwrap()
        );
    }

    #[test]
    fn test_select_ipv6_tiebreaks_on_valid_lifetime() {
        use ifaddrsx::{AddrFlags, DadState, IfAddr, Interface, IpNetwork};

        let mut addr_shorter_valid =
            IfAddr::new("2409:8a20:893:9410::10/64".parse::<IpNetwork>().unwrap());
        addr_shorter_valid.flags = AddrFlags::PREFERRED;
        addr_shorter_valid.dad_state = DadState::Preferred;
        addr_shorter_valid.preferred_lifetime = Some(1800);
        addr_shorter_valid.valid_lifetime = Some(3600);

        let mut addr_longer_valid =
            IfAddr::new("2409:8a20:890:35d0::20/64".parse::<IpNetwork>().unwrap());
        addr_longer_valid.flags = AddrFlags::PREFERRED;
        addr_longer_valid.dad_state = DadState::Preferred;
        addr_longer_valid.preferred_lifetime = Some(1800);
        addr_longer_valid.valid_lifetime = Some(7200);

        let mut iface = Interface::default();
        iface.name = "Local".to_string();
        iface.ips = vec![addr_shorter_valid, addr_longer_valid];

        let fetcher = InterfaceIpFetcher::new(
            None,
            Some("Local".to_string()),
            None,
            None,
            false,
            false,
            false,
        );
        let selected = fetcher.select_ipv6_from_interfaces(&[iface]).unwrap();
        assert_eq!(
            selected,
            "2409:8a20:890:35d0::20".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn test_select_ipv4_prefers_longer_lifetime() {
        use ifaddrsx::{AddrFlags, DadState, IfAddr, Interface, IpNetwork};

        let mut old_v4 = IfAddr::new("198.51.100.10/24".parse::<IpNetwork>().unwrap());
        old_v4.flags = AddrFlags::PREFERRED;
        old_v4.dad_state = DadState::Preferred;
        old_v4.preferred_lifetime = Some(1200);
        old_v4.valid_lifetime = Some(2400);

        let mut new_v4 = IfAddr::new("198.51.100.20/24".parse::<IpNetwork>().unwrap());
        new_v4.flags = AddrFlags::PREFERRED;
        new_v4.dad_state = DadState::Preferred;
        new_v4.preferred_lifetime = Some(3600);
        new_v4.valid_lifetime = Some(7200);

        let mut iface = Interface::default();
        iface.name = "Local".to_string();
        iface.ips = vec![old_v4, new_v4];

        let fetcher = InterfaceIpFetcher::new(
            Some("Local".to_string()),
            None,
            None,
            None,
            false,
            false,
            false,
        );
        let selected = fetcher.select_ipv4_from_interfaces(&[iface]).unwrap();
        assert_eq!(selected, "198.51.100.20".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn test_is_global_unicast_ipv6() {
        // Global unicast (2000::/3)
        let gua: Ipv6Addr = "240e:3a1:ec9:e531::1".parse().unwrap();
        assert!(gua.is_global_unicast_ipv6());

        let cloudflare_dns: Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        assert!(cloudflare_dns.is_global_unicast_ipv6());

        // Link-local (fe80::/10) - not global unicast
        let link_local: Ipv6Addr = "fe80::1".parse().unwrap();
        assert!(!link_local.is_global_unicast_ipv6());

        // Unique local / private (fd00::/8) - not global unicast
        let ula: Ipv6Addr = "fd12:3456:789a::1".parse().unwrap();
        assert!(!ula.is_global_unicast_ipv6());

        // Loopback (::1) - not global unicast
        let loopback: Ipv6Addr = "::1".parse().unwrap();
        assert!(!loopback.is_global_unicast_ipv6());
    }
}
