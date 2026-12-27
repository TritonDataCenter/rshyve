// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The state change hook. zoneadmd runs it before and after each step
//! of a zone's life as
//! `statechange pre|post <zone> <zonepath> <state> <command> [<arg>]`.

use std::path::Path;

use anyhow::{Context, Result};

use crate::install::Usage;
use crate::run;
use crate::vnic;
use crate::zonecfg::ZoneCfg;

// zoneadmd's command numbers.
const CMD_READY: &str = "0";
const CMD_HALT: &str = "4";
const CMD_UNMOUNT: &str = "8";
const STATE_DOWN: &str = "6";

const IPF: &str = "/usr/sbin/ipf";

/// zoneadmd reads these attrs to decide where the zone's console and
/// the hypervisor's output are logged.
const FORCED_ATTRS: [(&str, &str); 2] =
    [("zlog-mode", "g--"), ("zlog-name", "platform.log")];

fn fix_forced_attrs(
    log: &slog::Logger,
    zone: &str,
    cfg: &ZoneCfg,
) -> Result<()> {
    for (attr, want) in FORCED_ATTRS {
        if cfg.attr(attr) == Some(want) {
            continue;
        }
        slog::info!(log, "setting zone attr"; "attr" => attr, "value" => want);
        run::run(
            run::ZONECFG,
            &[
                "-z",
                zone,
                &format!(
                    "remove -F attr name={attr}; add attr; set type=string; \
                     set name={attr}; set value=\"{want}\"; end;"
                ),
            ],
        )?;
    }
    Ok(())
}

/// Load the rules fwadm wrote for this zone, if it wrote any.
fn setup_firewall(zone: &str, zonepath: &Path) -> Result<()> {
    let conf = zonepath.join("config/ipf.conf");
    if !conf.exists() {
        return Ok(());
    }
    let conf6 = zonepath.join("config/ipf6.conf");
    run::run(IPF, &["-GE", zone]).context("enabling ipfilter")?;
    run::run(IPF, &["-GFa", zone]).context("flushing ipfilter (IPv4)")?;
    run::run(IPF, &["-6GFa", zone]).context("flushing ipfilter (IPv6)")?;
    run::run(IPF, &["-Gf", &conf.to_string_lossy(), zone])
        .context("loading the IPv4 ipfilter rules")?;
    if conf6.exists() {
        run::run(IPF, &["-6Gf", &conf6.to_string_lossy(), zone])
            .context("loading the IPv6 ipfilter rules")?;
    }
    run::run(IPF, &["-Gy", zone]).context("syncing ipfilter interfaces")
}

/// zoneadmd could not unmount `mountpoint`. A global zone shell sitting
/// in it is ended; any other process there is reported, and zoneadmd
/// tries the unmount again either way.
fn cleanup_mount(log: &slog::Logger, zone: &str, mountpoint: &str) {
    let pids = match run::output("/usr/sbin/fuser", &["-c", mountpoint]) {
        Ok(out) => out,
        Err(e) => {
            slog::warn!(log, "cannot list users of a busy mount";
                "mount" => mountpoint, "error" => %e);
            return;
        }
    };
    let mut found = false;
    for pid in pids.split_ascii_whitespace() {
        let Ok(pid_num) = pid.parse::<libc::pid_t>() else {
            continue;
        };
        found = true;
        let field = |name: &str| {
            run::output("/usr/bin/ps", &["-o", &format!("{name}="), "-p", pid])
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let tty = field("tty");
        let args = field("args");
        if !tty.is_empty() && tty != "?" {
            let msg = format!(
                "zone {zone}: killing global zone shell {pid} ({args}) \
                 under {mountpoint}"
            );
            slog::warn!(log, "{msg}");
            crate::sys::syslog_err(&msg);
            // SAFETY: kill takes no pointers.
            unsafe { libc::kill(pid_num, libc::SIGKILL) };
        } else {
            let msg = format!(
                "zone {zone}: global zone process {pid} ({args}) under \
                 {mountpoint} is blocking shutdown"
            );
            slog::error!(log, "{msg}");
            crate::sys::syslog_err(&msg);
        }
    }
    if found {
        // Give a killed shell time to go before zoneadmd retries.
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

pub fn run(log: &slog::Logger, args: &[String], cfg: &ZoneCfg) -> Result<()> {
    let [phase, zone, zonepath, state, cmd, rest @ ..] = args else {
        return Err(Usage(
            "statechange pre|post <zone> <zonepath> <state> <command>".into(),
        )
        .into());
    };
    let zonepath = Path::new(zonepath);
    match (phase.as_str(), cmd.as_str()) {
        ("pre", CMD_READY) => {
            fix_forced_attrs(log, zone, cfg)?;
            let uname = rustix::system::uname();
            let stamp = format!("{}\n", uname.version().to_string_lossy());
            std::fs::write(zonepath.join("lastbooted"), stamp)
                .context("cannot write lastbooted")
        }
        ("pre", CMD_HALT) => {
            vnic::remove_flows(log, zone, cfg);
            Ok(())
        }
        ("post", CMD_READY) => {
            let done = vnic::setup(log, zone, cfg)
                .and_then(|()| setup_firewall(zone, zonepath));
            if done.is_err() {
                // A zone cannot be torn down while one of its links has
                // flows, and after a failure here the halt hook is not
                // given the zone's configuration.
                vnic::remove_flows(log, zone, cfg);
            }
            done
        }
        ("post", CMD_UNMOUNT) if state == STATE_DOWN => {
            if let Some(mountpoint) = rest.first() {
                cleanup_mount(log, zone, mountpoint);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
