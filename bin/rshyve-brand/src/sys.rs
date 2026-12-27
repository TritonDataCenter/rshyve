// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The few illumos calls the hooks make that no crate here wraps.

use std::ffi::CString;
use std::io::{Error, Result};

use libc::{c_char, c_int, c_void};

/// `ZONE_ATTR_INITRESTART0` from `sys/zone.h`.
const ZONE_ATTR_INITRESTART0: c_int = 22;

extern "C" {
    fn getzoneidbyname(name: *const c_char) -> c_int;
    fn zone_setattr(
        zoneid: c_int,
        attr: c_int,
        valp: *mut c_void,
        size: usize,
    ) -> c_int;
    fn core_set_options(options: c_int) -> c_int;
}

/// Have the kernel start init again when it exits 0. rshyve exits 0
/// when the guest asks for a reboot it cannot do in place.
pub fn restart_init_on_exit_0(zone: &str) -> Result<()> {
    let name = CString::new(zone)
        .map_err(|_| Error::other("zone name contains a NUL"))?;
    // SAFETY: `name` is a NUL-terminated string.
    let zoneid = unsafe { getzoneidbyname(name.as_ptr()) };
    if zoneid < 0 {
        return Err(Error::other(format!("zone {zone} does not exist")));
    }
    if zoneid == 0 {
        return Err(Error::other("refusing to act on the global zone"));
    }
    // SAFETY: this attribute takes no value.
    let rc = unsafe {
        zone_setattr(zoneid, ZONE_ATTR_INITRESTART0, std::ptr::null_mut(), 0)
    };
    if rc < 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

/// Turn off core dumps for this process and what it execs.
pub fn disable_core_dumps() {
    // SAFETY: the call takes no pointers. A failure leaves the zone's
    // default in place, which is not worth refusing to boot over.
    unsafe { core_set_options(0) };
}

/// Send one line to syslog as daemon.err, where the brand's ksh hooks
/// reported their failures.
pub fn syslog_err(msg: &str) {
    let Ok(msg) = CString::new(msg.replace('\0', " ")) else {
        return;
    };
    // SAFETY: the format is a literal `%s` and `msg` a valid C string.
    unsafe {
        libc::syslog(
            libc::LOG_DAEMON | libc::LOG_ERR,
            c"%s".as_ptr(),
            msg.as_ptr(),
        );
    }
}
