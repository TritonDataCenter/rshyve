// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Every hook of the `rshyve` zone brand, in one program.
//!
//! The brand's `config.xml` names this binary for install, attach,
//! detach, uninstall, boot and both state change hooks, and names its
//! `init` link as the zone's init.

// Only the illumos build reaches the hooks; other hosts build this for
// the unit tests of the parts that decide.
#![cfg_attr(not(target_os = "illumos"), allow(dead_code))]

use std::process::ExitCode;

mod argv;
mod boot;
mod cmdfile;
mod firmware;
mod install;
mod net;
mod program;
mod run;
mod zonecfg;
mod zonefs;

#[cfg(target_os = "illumos")]
mod init;
#[cfg(target_os = "illumos")]
mod state;
#[cfg(target_os = "illumos")]
mod sys;
#[cfg(target_os = "illumos")]
mod vnic;

// What zoneadm expects from a brand hook (`libzonecfg.h`).
const ZONE_SUBPROC_USAGE: u8 = 253;
const ZONE_SUBPROC_FATAL: u8 = 255;

fn logger() -> slog::Logger {
    use slog::Drain;
    let decorator = slog_term::PlainSyncDecorator::new(std::io::stderr());
    let drain = slog_term::FullFormat::new(decorator)
        .use_utc_timestamp()
        .build()
        .fuse();
    slog::Logger::root(drain, slog::o!("component" => "rshyve-brand"))
}

#[cfg(target_os = "illumos")]
fn dispatch(log: &slog::Logger, args: &[String]) -> anyhow::Result<()> {
    use install::Usage;
    let Some((hook, rest)) = args.split_first() else {
        return Err(Usage("no hook named".into()).into());
    };
    match hook.as_str() {
        "boot" => match rest {
            [zone, zonepath] => {
                boot::run(zone, zonepath, &zonecfg::ZoneCfg::from_env())
            }
            _ => Err(Usage("boot <zone> <zonepath>".into()).into()),
        },
        "statechange" => state::run(log, rest, &zonecfg::ZoneCfg::from_env()),
        "install" => install::install(log, rest),
        "attach" => install::attach(log, rest),
        "detach" => install::detach(rest),
        "uninstall" => install::uninstall(log, rest),
        other => Err(Usage(format!("unknown hook '{other}'")).into()),
    }
}

#[cfg(target_os = "illumos")]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let log = logger();
    let invoked_as = args
        .first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .and_then(|n| n.to_str());
    if invoked_as == Some("init") {
        let e = init::run(&log);
        slog::error!(log, "{e:#}");
        return ExitCode::FAILURE;
    }
    match dispatch(&log, args.get(1..).unwrap_or_default()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let hook = args.get(1).map_or("", String::as_str);
            slog::error!(log, "{e:#}"; "hook" => hook);
            sys::syslog_err(&format!("rshyve brand {hook} hook: {e:#}"));
            if e.downcast_ref::<install::Usage>().is_some() {
                ExitCode::from(ZONE_SUBPROC_USAGE)
            } else {
                ExitCode::from(ZONE_SUBPROC_FATAL)
            }
        }
    }
}

#[cfg(not(target_os = "illumos"))]
fn main() -> ExitCode {
    slog::error!(logger(), "the rshyve brand only exists on illumos");
    ExitCode::from(ZONE_SUBPROC_FATAL)
}
