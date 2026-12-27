// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The zone's init: become rshyve with the command line the boot hook
//! left.

use std::ffi::CString;

use anyhow::{anyhow, Context, Error, Result};
use rustix::fs::{open, Mode, OFlags};

use crate::{cmdfile, program, sys};

/// The kernel starts init with no usable descriptors. zoneadmd logs
/// what the zone writes to `/dev/zfd/1` and `/dev/zfd/2`.
fn redirect_stdio() -> Result<()> {
    let null = open("/dev/null", OFlags::RDONLY, Mode::empty())
        .context("cannot open /dev/null")?;
    rustix::stdio::dup2_stdin(&null).context("cannot set up stdin")?;
    let out = open("/dev/zfd/1", OFlags::WRONLY, Mode::empty())
        .context("cannot open /dev/zfd/1")?;
    rustix::stdio::dup2_stdout(&out).context("cannot set up stdout")?;
    let err = open("/dev/zfd/2", OFlags::WRONLY, Mode::empty())
        .context("cannot open /dev/zfd/2")?;
    rustix::stdio::dup2_stderr(&err).context("cannot set up stderr")?;
    Ok(())
}

fn exec(log: &slog::Logger) -> Result<()> {
    redirect_stdio()?;
    let file = format!("/{}", cmdfile::FILE);
    let bytes =
        std::fs::read(&file).with_context(|| format!("cannot read {file}"))?;
    let words = cmdfile::decode(&bytes)?;
    // The boot hook puts the program first, then its arguments.
    let (path, args) = words
        .split_first()
        .filter(|(_, args)| !args.is_empty())
        .ok_or_else(|| anyhow!("{file} names no program or no arguments"))?;
    let path = path.to_str().context("the program path is not UTF-8")?;
    program::check(path)?;
    if path != program::RSHYVE {
        slog::info!(log, "running the rshyve the zone configuration names";
            "program" => path);
    }
    let program = CString::new(path).context("the program path has a NUL")?;
    let mut argv: Vec<*const libc::c_char> =
        args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    // SAFETY: `program` and every element of `argv` are NUL-terminated
    // strings that outlive the call, and `argv` ends with a null.
    unsafe { libc::execv(program.as_ptr(), argv.as_ptr()) };
    Err(Error::from(std::io::Error::last_os_error())
        .context(format!("cannot exec {path}")))
}

/// Returns only when rshyve could not be started.
pub fn run(log: &slog::Logger) -> Error {
    sys::disable_core_dumps();
    match exec(log) {
        Err(e) => e,
        Ok(()) => anyhow!("exec returned"),
    }
}
