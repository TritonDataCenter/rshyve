// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The zone's VNICs: what to create and which link properties keep a
//! guest from spoofing addresses it was not given.
//!
//! The rules are those of the SmartOS brands' shared `statechange`
//! hook. This module decides; `vnic.rs` talks to the kernel.

use std::collections::BTreeSet;

use anyhow::{anyhow, bail, Result};

use crate::zonecfg::ZoneCfg;

const DEFAULT_MTU: u32 = 1500;

/// One VNIC the zone should have.
#[derive(Debug, PartialEq, Eq)]
pub struct NicPlan {
    pub name: String,
    /// A NIC tag, a link name, or an overlay rule as `<tag>/<id>`.
    pub global_nic: String,
    pub mac: Option<[u8; 6]>,
    /// 0 for none.
    pub vlan: u16,
    pub mtu: u32,
    /// Link properties to set once the VNIC is in the zone, in order.
    pub props: Vec<(&'static str, Vec<String>)>,
    /// TCP ports the guest may not connect out to.
    pub blocked_ports: Vec<u16>,
}

pub fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = s.split(':');
    for byte in &mut mac {
        let part = parts.next().ok_or_else(|| anyhow!("bad MAC '{s}'"))?;
        if part.is_empty() || part.len() > 2 {
            bail!("bad MAC '{s}'");
        }
        *byte = u8::from_str_radix(part, 16)
            .map_err(|_| anyhow!("bad MAC '{s}'"))?;
    }
    if parts.next().is_some() {
        bail!("bad MAC '{s}'");
    }
    Ok(mac)
}

/// A dotted netmask as a prefix length.
fn netmask_prefix(mask: &str) -> Result<u32> {
    let addr: std::net::Ipv4Addr =
        mask.parse().map_err(|_| anyhow!("bad netmask '{mask}'"))?;
    let bits = u32::from(addr);
    if bits.leading_ones() + bits.trailing_zeros() != 32 {
        bail!("bad netmask '{mask}'");
    }
    Ok(bits.leading_ones())
}

fn list(value: Option<&str>) -> impl Iterator<Item = &str> {
    value.unwrap_or("").split(',').filter(|v| !v.is_empty())
}

/// Plan every VNIC of the zone. `None` means the zone shares the global
/// zone's IP stack and has no VNICs of its own.
pub fn plan(cfg: &ZoneCfg) -> Result<Option<Vec<NicPlan>>> {
    let mut plans = Vec::new();
    for nic in cfg.nets() {
        if cfg.net(nic, "address").is_some() {
            return Ok(None);
        }
        // No global-nic: a physical NIC given to the zone whole.
        let Some(global_nic) = cfg.net(nic, "global-nic") else {
            continue;
        };
        plans.push(
            plan_nic(cfg, nic, global_nic)
                .map_err(|e| anyhow!("VNIC {nic}: {e}"))?,
        );
    }
    Ok(Some(plans))
}

fn plan_nic(cfg: &ZoneCfg, nic: &str, global_nic: &str) -> Result<NicPlan> {
    let flag = |prop| cfg.net_flag(nic, prop);

    // Configurations from before `ips` existed carry `ip` and `netmask`.
    let ips: Vec<String> = match (cfg.net(nic, "ips"), cfg.net(nic, "ip")) {
        (Some(ips), _) => list(Some(ips)).map(str::to_string).collect(),
        (None, Some(ip)) => vec![match cfg.net(nic, "netmask") {
            Some(mask) => format!("{ip}/{}", netmask_prefix(mask)?),
            None => ip.to_string(),
        }],
        (None, None) => Vec::new(),
    };
    let cids: Vec<String> = list(cfg.net(nic, "allowed-dhcp-cids"))
        .map(str::to_string)
        .collect();

    // A DHCP server answers from addresses that are not its own.
    let dhcp = flag("dhcp-server") || flag("allow-dhcp-spoofing");
    let ip_spoof = dhcp || flag("allow-ip-spoofing");

    let mut props: Vec<(&'static str, Vec<String>)> = Vec::new();
    let mut protection = Vec::new();
    if !flag("allow-mac-spoofing") {
        protection.push("mac-nospoof");
    }
    if !ip_spoof {
        protection.push("ip-nospoof");
    }
    if !flag("allow-restricted-traffic") {
        protection.push("restricted");
    }
    if !dhcp {
        protection.push("dhcp-nospoof");
    }
    if !protection.is_empty() {
        props.push((
            "protection",
            protection.into_iter().map(str::to_string).collect(),
        ));
    }

    let dynamic = ips.iter().any(|ip| ip == "dhcp" || ip == "addrconf");
    if !ip_spoof {
        // With ip-nospoof the guest may only use the addresses listed.
        let mut allowed = BTreeSet::new();
        let mut methods = Vec::new();
        for ip in &ips {
            match ip.as_str() {
                "dhcp" => methods.push("dhcpv4".to_string()),
                "addrconf" => methods.push("addrconf".to_string()),
                ip => {
                    allowed.insert(
                        ip.split_once('/').map_or(ip, |(a, _)| a).to_string(),
                    );
                }
            }
        }
        allowed.extend(list(cfg.net(nic, "allowed-ips")).map(str::to_string));
        if !allowed.is_empty() {
            props.push(("allowed-ips", allowed.into_iter().collect()));
        }
        if !methods.is_empty() {
            props.push(("dynamic-methods", methods));
        }
    }
    if !dhcp && !cids.is_empty() {
        props.push(("allowed-dhcp-cids", cids));
    } else if !dhcp && dynamic {
        props.push(("allow-all-dhcp-cids", vec!["true".to_string()]));
    }
    if flag("allow-unfiltered-promisc") {
        props.push(("promisc-filtered", vec!["off".to_string()]));
    }

    let vlan = match cfg.net(nic, "vlan-id") {
        None => 0,
        Some(v) => match v.parse::<u16>() {
            Ok(id) if id <= 4094 => id,
            _ => bail!("bad VLAN id '{v}'"),
        },
    };
    let mtu = match cfg.net(nic, "mtu") {
        None => DEFAULT_MTU,
        Some(v) => v.parse().map_err(|_| anyhow!("bad MTU '{v}'"))?,
    };
    let blocked_ports = list(cfg.net(nic, "blocked-outgoing-ports"))
        .map(|p| p.parse().map_err(|_| anyhow!("bad port '{p}'")))
        .collect::<Result<_>>()?;

    Ok(NicPlan {
        name: nic.to_string(),
        global_nic: global_nic.to_string(),
        mac: cfg.net(nic, "mac-addr").map(parse_mac).transpose()?,
        vlan,
        mtu,
        props,
        blocked_ports,
    })
}

/// An overlay rule reference: `<tag>/<id>`, where the tag is letters,
/// digits and `_`.
pub fn overlay_ref(global_nic: &str) -> Option<(&str, u32)> {
    let (tag, id) = global_nic.split_once('/')?;
    let tag_ok = !tag.is_empty()
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let id_ok = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    (tag_ok && id_ok).then(|| id.parse().ok().map(|id| (tag, id)))?
}

/// A proteus port: `proteusN`. Its link class is shared with other
/// drivers, so the name is what tells one.
pub fn is_proteus_port(link: &str) -> bool {
    link.strip_prefix("proteus").is_some_and(|n| {
        !n.is_empty()
            && !n.starts_with('0')
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The link a NIC tag names, from `sysinfo -p` output.
pub fn tag_link<'a>(sysinfo: &'a str, tag: &str) -> Option<&'a str> {
    let key = format!("NIC_{tag}=");
    sysinfo
        .lines()
        .find_map(|l| l.strip_prefix(&key))
        .map(|v| v.trim().trim_matches('\''))
        .filter(|v| !v.is_empty())
}

/// The name `flowadm` gives the flow that blocks one port. It is under
/// 31 bytes so that each flow keeps its own kstats.
pub fn flow_name(mac: &[u8; 6], port: u16) -> String {
    let mac: Vec<String> = mac.iter().map(|b| format!("{b:x}")).collect();
    format!("f{}_br_{port}", mac.join("_"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &[(&str, &str)]) -> ZoneCfg {
        ZoneCfg::from_vars(
            vars.iter().map(|(k, v)| (format!("_ZONECFG_{k}"), *v)),
        )
    }

    fn one(vars: &[(&str, &str)]) -> NicPlan {
        let mut all = vec![
            ("net_resources", "net0"),
            ("net_net0_global_nic", "external"),
        ];
        all.extend_from_slice(vars);
        plan(&cfg(&all)).unwrap().unwrap().remove(0)
    }

    fn prop<'a>(p: &'a NicPlan, name: &str) -> Option<Vec<&'a str>> {
        p.props
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.iter().map(String::as_str).collect())
    }

    #[test]
    fn a_plain_nic_is_fully_protected() {
        let p = one(&[
            ("net_net0_mac_addr", "02:f6:cc:a3:95:16"),
            ("net_net0_ips", "192.0.2.5/20,fd00::5/64"),
            ("net_net0_ip", "192.0.2.5"),
        ]);
        assert_eq!(p.mac, Some([0x02, 0xf6, 0xcc, 0xa3, 0x95, 0x16]));
        assert_eq!(p.mtu, 1500);
        assert_eq!(p.vlan, 0);
        assert_eq!(
            prop(&p, "protection").unwrap(),
            ["mac-nospoof", "ip-nospoof", "restricted", "dhcp-nospoof"]
        );
        assert_eq!(prop(&p, "allowed-ips").unwrap(), ["192.0.2.5", "fd00::5"]);
        assert_eq!(prop(&p, "dynamic-methods"), None);
        assert_eq!(prop(&p, "allow-all-dhcp-cids"), None);
    }

    #[test]
    fn an_old_config_uses_ip_and_netmask() {
        let p = one(&[
            ("net_net0_ip", "10.0.0.9"),
            ("net_net0_netmask", "255.255.240.0"),
            ("net_net0_allowed_ips", "10.0.0.10,10.0.0.9"),
        ]);
        assert_eq!(prop(&p, "allowed-ips").unwrap(), ["10.0.0.10", "10.0.0.9"]);
        assert_eq!(netmask_prefix("255.255.240.0").unwrap(), 20);
        assert!(netmask_prefix("255.0.255.0").is_err());
    }

    #[test]
    fn dhcp_addresses_become_dynamic_methods() {
        let p = one(&[("net_net0_ips", "dhcp,addrconf")]);
        assert_eq!(prop(&p, "allowed-ips"), None);
        assert_eq!(
            prop(&p, "dynamic-methods").unwrap(),
            ["dhcpv4", "addrconf"]
        );
        assert_eq!(prop(&p, "allow-all-dhcp-cids").unwrap(), ["true"]);

        let p = one(&[
            ("net_net0_ips", "dhcp"),
            ("net_net0_allowed_dhcp_cids", "0x01aa,0x01bb"),
        ]);
        assert_eq!(
            prop(&p, "allowed-dhcp-cids").unwrap(),
            ["0x01aa", "0x01bb"]
        );
        assert_eq!(prop(&p, "allow-all-dhcp-cids"), None);
    }

    #[test]
    fn a_dhcp_server_may_spoof_ips_but_not_macs() {
        let p = one(&[
            ("net_net0_dhcp_server", "true"),
            ("net_net0_ips", "10.0.0.2/24"),
        ]);
        assert_eq!(
            prop(&p, "protection").unwrap(),
            ["mac-nospoof", "restricted"]
        );
        assert_eq!(prop(&p, "allowed-ips"), None);
    }

    #[test]
    fn every_allowance_set_leaves_no_protection() {
        let p = one(&[
            ("net_net0_allow_mac_spoofing", "1"),
            ("net_net0_allow_ip_spoofing", "true"),
            ("net_net0_allow_restricted_traffic", "true"),
            ("net_net0_allow_dhcp_spoofing", "true"),
            ("net_net0_allow_unfiltered_promisc", "true"),
        ]);
        assert_eq!(prop(&p, "protection"), None);
        assert_eq!(prop(&p, "promisc-filtered").unwrap(), ["off"]);
    }

    #[test]
    fn vlan_mtu_and_ports_are_validated() {
        let p = one(&[
            ("net_net0_vlan_id", "311"),
            ("net_net0_mtu", "8930"),
            ("net_net0_blocked_outgoing_ports", "25,465"),
        ]);
        assert_eq!((p.vlan, p.mtu), (311, 8930));
        assert_eq!(p.blocked_ports, [25, 465]);

        for bad in [
            ("net_net0_vlan_id", "4095"),
            ("net_net0_mtu", "big"),
            ("net_net0_blocked_outgoing_ports", "25,smtp"),
            ("net_net0_mac_addr", "02:f6:cc:a3:95"),
        ] {
            let vars = [
                ("net_resources", "net0"),
                ("net_net0_global_nic", "external"),
                bad,
            ];
            assert!(plan(&cfg(&vars)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_shared_stack_zone_and_a_physical_nic_get_no_vnic() {
        let shared = cfg(&[
            ("net_resources", "net0"),
            ("net_net0_address", "10.0.0.1"),
            ("net_net0_global_nic", "external"),
        ]);
        assert_eq!(plan(&shared).unwrap(), None);

        let physical = cfg(&[("net_resources", "ixgbe3")]);
        assert_eq!(plan(&physical).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn macs_parse_with_or_without_leading_zeros() {
        assert_eq!(
            parse_mac("2:8:20:6e:29:58").unwrap(),
            [2, 8, 0x20, 0x6e, 0x29, 0x58]
        );
        for bad in ["", "02:08:20:6e:29", "02:08:20:6e:29:58:00", "gg::::::"] {
            assert!(parse_mac(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_overlay_reference_is_a_tag_and_a_number() {
        assert_eq!(overlay_ref("sdc_sdn/23"), Some(("sdc_sdn", 23)));
        for not in ["external", "sdc_sdn/", "/23", "a-b/23", "a/2b", "a/1/2"] {
            assert_eq!(overlay_ref(not), None, "{not}");
        }
    }

    #[test]
    fn a_nic_tag_resolves_through_sysinfo() {
        let sysinfo = "Nic_Tags=external,admin\nNIC_external='aggr0'\n\
                       NIC_admin='ixgbe0'\nNIC_empty=''\n";
        assert_eq!(tag_link(sysinfo, "external"), Some("aggr0"));
        assert_eq!(tag_link(sysinfo, "admin"), Some("ixgbe0"));
        assert_eq!(tag_link(sysinfo, "empty"), None);
        assert_eq!(tag_link(sysinfo, "ext"), None);
    }

    #[test]
    fn a_proteus_port_is_told_by_its_name() {
        assert!(is_proteus_port("proteus158091706"));
        assert!(is_proteus_port("proteus7"));
        for not in ["proteus", "proteus0", "proteus07", "proteus1a", "xde0"] {
            assert!(!is_proteus_port(not), "{not}");
        }
    }

    #[test]
    fn a_flow_name_is_short_and_unique_per_port() {
        let name = flow_name(&[0x02, 0x08, 0x20, 0x0a, 0x0b, 0xff], 25);
        assert_eq!(name, "f2_8_20_a_b_ff_br_25");
        assert!(flow_name(&[0xff; 6], 65535).len() < 31);
    }
}
