// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Platform commands with no library interface this crate can call:
//! `zfs`, `zonecfg`, `ipf`, `flowadm`, `fuser` and overlay creation.
//! None of them is on the path of an ordinary boot or halt.

use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

pub const ZFS: &str = "/usr/sbin/zfs";
pub const ZONECFG: &str = "/usr/sbin/zonecfg";

/// Run `program` and return its standard output.
pub fn output(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .env_clear()
        .env("PATH", "/usr/bin:/usr/sbin")
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run `program` for its effect.
pub fn run(program: &str, args: &[&str]) -> Result<()> {
    output(program, args).map(drop)
}

/// The value of one zonecfg attr, read with `zonecfg info`. For a hook
/// zoneadm runs itself, which gets no `_ZONECFG_` environment.
pub fn zonecfg_attr(zone: &str, name: &str) -> Result<Option<String>> {
    let out = output(
        ZONECFG,
        &["-z", zone, "info", "attr", &format!("name={name}")],
    )?;
    Ok(parse_attr_value(&out))
}

fn parse_attr_value(info: &str) -> Option<String> {
    info.lines()
        .find_map(|l| l.trim_start().strip_prefix("value: "))
        .map(|v| v.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attr_value_is_read_from_zonecfg_info() {
        let info = "attr:\n\tname: ram\n\ttype: string\n\tvalue: 2048\n";
        assert_eq!(parse_attr_value(info).as_deref(), Some("2048"));
        assert_eq!(parse_attr_value(""), None);
    }
}
