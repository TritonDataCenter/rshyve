// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The zone configuration as zoneadmd hands it to a brand hook.
//!
//! zoneadmd exports the zone's `net`, `device` and `attr` resources as
//! `_ZONECFG_<resource>_<instance>_<property>` environment variables
//! (`setup_subproc_env` in `zoneadmd.c`). Every byte of a name that is
//! not alphanumeric becomes `_`.

use std::collections::HashMap;

const PREFIX: &str = "_ZONECFG_";

/// The `_ZONECFG_*` variables of one hook invocation.
#[derive(Debug, Default)]
pub struct ZoneCfg {
    vars: HashMap<String, String>,
}

/// zoneadmd's `sanitize_env_var_name`.
pub fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

impl ZoneCfg {
    pub fn from_env() -> Self {
        Self::from_vars(std::env::vars_os().filter_map(|(k, v)| {
            Some((k.into_string().ok()?, v.into_string().ok()?))
        }))
    }

    pub fn from_vars<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .filter(|(k, _)| k.starts_with(PREFIX))
            .collect();
        Self { vars }
    }

    /// A variable by the part of its name after `_ZONECFG_`. zoneadmd
    /// exports an unset property as an empty string, so empty is absent.
    fn get(&self, suffix: &str) -> Option<&str> {
        self.vars
            .get(&format!("{PREFIX}{}", sanitize(suffix)))
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    pub fn uuid(&self) -> Option<&str> {
        self.get("uuid")
    }

    /// The zone's persistent id, which names its VMM instance.
    pub fn did(&self) -> Option<&str> {
        self.get("did")
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.get(&format!("attr_{name}"))
    }

    pub fn attr_is_true(&self, name: &str) -> bool {
        self.attr(name) == Some("true")
    }

    fn resources(&self, kind: &str) -> Vec<&str> {
        self.get(&format!("{kind}_resources"))
            .map(|v| v.split_ascii_whitespace().collect())
            .unwrap_or_default()
    }

    /// The `physical` name of each `net` resource, in zonecfg order.
    pub fn nets(&self) -> Vec<&str> {
        self.resources("net")
    }

    pub fn net(&self, nic: &str, prop: &str) -> Option<&str> {
        self.get(&format!("net_{nic}_{prop}"))
    }

    /// `true` or `1`, as the brand's ksh hooks read a NIC flag.
    pub fn net_flag(&self, nic: &str, prop: &str) -> bool {
        matches!(self.net(nic, prop), Some("true" | "1"))
    }

    /// The sanitized `match` of each `device` resource.
    pub fn devices(&self) -> Vec<&str> {
        self.resources("device")
    }

    pub fn device(&self, dev: &str, prop: &str) -> Option<&str> {
        self.get(&format!("device_{dev}_{prop}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized_the_way_zoneadmd_does() {
        assert_eq!(
            sanitize("/dev/zvol/rdsk/zones/a-b/disk0"),
            "_dev_zvol_rdsk_zones_a_b_disk0"
        );
        let cfg = ZoneCfg::from_vars([
            ("_ZONECFG_attr_bhyve_extra_opts", "-S"),
            ("_ZONECFG_net_net0_global_nic", "external"),
            ("_ZONECFG_net_resources", "net0 net1 "),
            ("PATH", "/usr/bin"),
        ]);
        assert_eq!(cfg.attr("bhyve-extra-opts"), Some("-S"));
        assert_eq!(cfg.net("net0", "global-nic"), Some("external"));
        assert_eq!(cfg.nets(), ["net0", "net1"]);
    }

    #[test]
    fn an_empty_value_is_absent() {
        let cfg = ZoneCfg::from_vars([
            ("_ZONECFG_net_net0_address", ""),
            ("_ZONECFG_device_resources", ""),
        ]);
        assert_eq!(cfg.net("net0", "address"), None);
        assert!(cfg.devices().is_empty());
    }
}
