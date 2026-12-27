// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The install, attach, detach and uninstall hooks.
//!
//! An rshyve zone has no template image: its root holds only what the
//! brand creates, and the guest's disks are zvols under the zonepath
//! dataset, which whoever creates the zone makes first (`zoneadm
//! install -x nodataset`).

use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};

use crate::run::{self, ZFS};
use crate::zonefs;

/// A hook argument error. zoneadm reports it as a usage error.
#[derive(Debug)]
pub struct Usage(pub String);

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Usage {}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Opts {
    pub zone: String,
    pub zonepath: String,
    pub quota_gb: Option<String>,
    pub template: Option<String>,
    pub reprovision: bool,
}

/// Parse hook options the way the ksh hooks' `getopts` did. `spec` is a
/// getopts string: a letter, followed by `:` when it takes a value.
pub fn parse_opts(spec: &str, args: &[String]) -> Result<Opts, Usage> {
    let mut opts = Opts::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut chars = arg.chars();
        let (Some('-'), Some(letter)) = (chars.next(), chars.next()) else {
            return Err(Usage(format!("unexpected argument '{arg}'")));
        };
        let Some(at) = spec.find(letter) else {
            return Err(Usage(format!("unknown option -{letter}")));
        };
        let takes_value = spec[at + letter.len_utf8()..].starts_with(':');
        let attached = chars.as_str();
        let value = if !takes_value {
            if !attached.is_empty() {
                return Err(Usage(format!("unexpected argument '{arg}'")));
            }
            None
        } else if !attached.is_empty() {
            Some(attached.to_string())
        } else {
            Some(it.next().cloned().ok_or_else(|| {
                Usage(format!("option -{letter} needs a value"))
            })?)
        };
        match (letter, value) {
            ('z', Some(v)) => opts.zone = v,
            ('R', Some(v)) => opts.zonepath = v,
            ('q', Some(v)) => opts.quota_gb = Some(v),
            ('t', Some(v)) => opts.template = Some(v),
            ('r', None) => opts.reprovision = true,
            // -U and -F are accepted and not used.
            _ => {}
        }
    }
    if opts.zone.is_empty() || opts.zonepath.is_empty() {
        return Err(Usage("no zone path or name".to_string()));
    }
    if opts.zone.contains('/') {
        return Err(Usage(format!("bad zone name '{}'", opts.zone)));
    }
    Ok(opts)
}

/// The zonepath's parent directory and last component.
fn split_zonepath(zonepath: &str) -> Result<(&str, &str)> {
    let trimmed = zonepath.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((dir, base))
            if trimmed.starts_with('/')
                && !dir.is_empty()
                && !base.is_empty()
                && base != "."
                && base != ".." =>
        {
            Ok((dir, base))
        }
        _ => bail!("bad zonepath '{zonepath}'"),
    }
}

/// The ZFS dataset mounted at `dir`, from the text of `/etc/mnttab`.
fn dataset_mounted_at<'a>(mnttab: &'a str, dir: &str) -> Option<&'a str> {
    mnttab.lines().find_map(|line| {
        let mut f = line.split('\t');
        let (special, mountpoint, fstype) = (f.next()?, f.next()?, f.next()?);
        (mountpoint == dir && fstype == "zfs").then_some(special)
    })
}

/// The dataset that holds zone datasets, and this zone's name in it.
fn zone_dataset(zonepath: &str) -> Result<(String, String)> {
    let (dir, base) = split_zonepath(zonepath)?;
    let mnttab = std::fs::read_to_string("/etc/mnttab")
        .context("cannot read /etc/mnttab")?;
    let parent = dataset_mounted_at(&mnttab, dir)
        .ok_or_else(|| anyhow!("missing parent ZFS dataset for {dir}"))?;
    Ok((parent.to_string(), base.to_string()))
}

/// The quota of a zone's core dump dataset, in MiB: 100 GiB, or the
/// guest's RAM plus 20 GiB once that is larger.
fn core_quota_mib(ram_mib: u64) -> u64 {
    if ram_mib > 81920 {
        ram_mib.saturating_add(20480)
    } else {
        102400
    }
}

/// Give the zone a capped dataset for core dumps, so a zone that keeps
/// dumping core cannot fill the pool.
fn setup_cores(log: &slog::Logger, opts: &Opts) -> Result<()> {
    let (parent, base) = zone_dataset(&opts.zonepath)?;
    let ram = run::zonecfg_attr(&opts.zone, "ram")?
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| anyhow!("unable to find the ram attr of the zone"))?;
    let cores = Path::new(&opts.zonepath).join("cores");
    let dataset = format!("{parent}/cores/{base}");
    let created = run::run(
        ZFS,
        &[
            "create",
            "-o",
            &format!("quota={}m", core_quota_mib(ram)),
            "-o",
            &format!("mountpoint={}", cores.display()),
            &dataset,
        ],
    );
    match created {
        Ok(()) => {}
        // Attach and reprovision meet the dataset from the first install.
        Err(e) if e.to_string().contains("dataset already exists") => {}
        Err(e) => {
            slog::warn!(log, "no core dump dataset"; "dataset" => dataset,
                "error" => %e);
        }
    }
    Ok(())
}

pub fn install(log: &slog::Logger, args: &[String]) -> Result<()> {
    let opts = parse_opts("rR:t:U:q:z:", args)?;
    if opts.template.is_some() {
        return Err(Usage("the rshyve brand takes no template".into()).into());
    }
    let quota = opts.quota_gb.as_deref().unwrap_or("10");
    if quota.is_empty() || !quota.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Usage(format!("the quota {quota} is not a number")).into());
    }

    if !opts.reprovision {
        // A zone being received by a migration brings its datasets.
        let transition = run::zonecfg_attr(&opts.zone, "transition")?;
        if transition.is_some_and(|t| t.starts_with("receiving:")) {
            return Ok(());
        }
        let (parent, base) = zone_dataset(&opts.zonepath)?;
        // vmadm sets a quota and a reservation that cover the disks
        // before it installs, and zfs refuses a quota below the
        // reservation. The quota vmadm set stands in that case.
        if let Err(e) = run::run(
            ZFS,
            &[
                "set",
                &format!("quota={quota}g"),
                &format!("{parent}/{base}"),
            ],
        ) {
            slog::warn!(log, "zone dataset quota left as it is";
                "error" => %e);
        }
    }

    // A reprovision meets a root the guest's hypervisor could write to.
    let zonepath = zonefs::open_dir(Path::new(&opts.zonepath))?;
    zonefs::ensure_subdir(&zonepath, "config", 0o755)?;
    let root = zonefs::ensure_subdir(&zonepath, "root", 0o755)?;
    // The VNC and serial sockets live in the zone's /tmp.
    zonefs::ensure_subdir(&root, "tmp", 0o1777)?;
    // vmadm keeps its provisioning marker in the zone's /var/svc.
    let var = zonefs::ensure_subdir(&root, "var", 0o755)?;
    zonefs::ensure_subdir(&var, "svc", 0o755)?;
    setup_cores(log, &opts)
}

pub fn attach(log: &slog::Logger, args: &[String]) -> Result<()> {
    let opts = parse_opts("R:t:U:q:z:", args)?;
    setup_cores(log, &opts)
}

pub fn detach(args: &[String]) -> Result<()> {
    let opts = parse_opts("R:t:U:z:", args)?;
    let from = format!("/etc/zones/{}.xml", opts.zone);
    let to = Path::new(&opts.zonepath).join("SUNWdetached.xml");
    std::fs::copy(&from, &to)
        .with_context(|| format!("cannot copy {from} to {}", to.display()))?;
    Ok(())
}

pub fn uninstall(log: &slog::Logger, args: &[String]) -> Result<()> {
    let opts = parse_opts("FR:z:", args)?;
    let (parent, base) =
        zone_dataset(&opts.zonepath).map_err(|e| Usage(e.to_string()))?;
    let dataset = format!("{parent}/{base}");

    // A zonepath cloned from an image snapshot other than the image's
    // own @final leaves that snapshot behind.
    let origin =
        run::output(ZFS, &["get", "-H", "-ovalue", "origin", &dataset])
            .map(|o| o.trim().to_string())
            .unwrap_or_default();

    if let Err(e) =
        run::run(ZFS, &["destroy", "-rF", &format!("{parent}/cores/{base}")])
    {
        slog::info!(log, "no core dump dataset removed"; "error" => %e);
    }
    if let Err(first) = run::run(ZFS, &["destroy", "-rF", &dataset]) {
        slog::warn!(log, "zone dataset is busy, forcing the unmount";
            "dataset" => &dataset, "error" => %first);
        run::run(ZFS, &["destroy", "-rfF", &dataset])?;
    }
    if !origin.is_empty() && origin != "-" && !origin.ends_with("@final") {
        // Another clone may still use it. The zone's own dataset is gone,
        // so an error here would leave a zone no retry could uninstall.
        if let Err(e) = run::run(ZFS, &["destroy", "-F", &origin]) {
            slog::warn!(log, "origin snapshot left in place";
                "snapshot" => &origin, "error" => %e);
        }
    }
    match std::fs::remove_dir_all(&opts.zonepath) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            Err(e).with_context(|| format!("cannot remove {}", opts.zonepath))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn install_options_parse_like_getopts() {
        let opts = parse_opts(
            "rR:t:U:q:z:",
            &args(&["-z", "z1", "-R", "/zones/z1", "-q20", "-U", "u", "-r"]),
        )
        .unwrap();
        assert_eq!(
            opts,
            Opts {
                zone: "z1".into(),
                zonepath: "/zones/z1".into(),
                quota_gb: Some("20".into()),
                template: None,
                reprovision: true,
            }
        );
    }

    #[test]
    fn bad_options_are_usage_errors() {
        let spec = "FR:z:";
        for bad in [
            &["-z", "z1"][..],
            &["-R", "/zones/z1"],
            &["-z", "z1", "-R"],
            &["-z", "z1", "-R", "/zones/z1", "-q", "1"],
            &["-z", "z1", "-R", "/zones/z1", "extra"],
            &["-z", "a/b", "-R", "/zones/z1"],
            &["-Fx", "-z", "z1", "-R", "/zones/z1"],
        ] {
            assert!(parse_opts(spec, &args(bad)).is_err(), "{bad:?}");
        }
        assert!(parse_opts(
            spec,
            &args(&["-F", "-z", "z1", "-R", "/zones/z1"])
        )
        .is_ok());
    }

    #[test]
    fn a_zonepath_splits_into_parent_and_name() {
        assert_eq!(split_zonepath("/zones/u1").unwrap(), ("/zones", "u1"));
        assert_eq!(split_zonepath("/zones/u1/").unwrap(), ("/zones", "u1"));
        for bad in ["", "/", "/zones", "zones/u1", "/zones/..", "/zones/."] {
            assert!(split_zonepath(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_parent_dataset_comes_from_the_mount_table() {
        let mnttab = "zones\t/zones\tzfs\trw,devices\t1763577580\n\
                      swap\t/tmp\ttmpfs\txattr\t1763577590\n\
                      zones/u1\t/zones/u1\tzfs\trw\t1763577600\n";
        assert_eq!(dataset_mounted_at(mnttab, "/zones"), Some("zones"));
        assert_eq!(dataset_mounted_at(mnttab, "/tmp"), None);
        assert_eq!(dataset_mounted_at(mnttab, "/nope"), None);
    }

    #[test]
    fn the_core_quota_grows_with_a_large_guest() {
        assert_eq!(core_quota_mib(2048), 102400);
        assert_eq!(core_quota_mib(81920), 102400);
        assert_eq!(core_quota_mib(131072), 151552);
    }
}
