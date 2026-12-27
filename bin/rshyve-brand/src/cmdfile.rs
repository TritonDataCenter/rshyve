// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The file that carries the rshyve command line into the zone.
//!
//! The boot hook writes it from the global zone; the zone's init reads
//! it. It holds the path of the program to run and then the program's
//! arguments, each followed by a NUL.

use std::ffi::CString;

use anyhow::{bail, Result};

/// Relative to the zone root. `/var/run` is a tmpfs zoneadmd mounts
/// when it readies the zone.
pub const DIR: &str = "var/run/rshyve";
pub const FILE: &str = "var/run/rshyve/argv";
/// The VNC password, which `ps` would show if it were an argument.
pub const VNC_PASSWORD: &str = "var/run/rshyve/vnc-password";

pub fn encode(args: &[String]) -> Result<Vec<u8>> {
    if args.is_empty() {
        bail!("empty argument vector");
    }
    let mut out = Vec::new();
    for arg in args {
        if arg.contains('\0') {
            bail!("argument contains a NUL: {arg:?}");
        }
        out.extend_from_slice(arg.as_bytes());
        out.push(0);
    }
    Ok(out)
}

pub fn decode(bytes: &[u8]) -> Result<Vec<CString>> {
    let Some((&0, body)) = bytes.split_last() else {
        bail!("argument file is empty or does not end with a NUL");
    };
    Ok(body
        .split(|b| *b == 0)
        .map(|arg| CString::new(arg).expect("split on NUL leaves none"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_round_trip_with_blanks_and_empties() {
        let args: Vec<String> =
            ["rshyve", "-B", "1,family=Virtual Machine", ""]
                .iter()
                .map(|s| s.to_string())
                .collect();
        let decoded = decode(&encode(&args).unwrap()).unwrap();
        let decoded: Vec<&str> =
            decoded.iter().map(|c| c.to_str().unwrap()).collect();
        assert_eq!(decoded, args);
    }

    #[test]
    fn a_truncated_or_empty_file_is_refused() {
        assert!(decode(b"").is_err());
        assert!(decode(b"rshyve\0-H").is_err());
        assert!(encode(&[]).is_err());
        assert!(encode(&["a\0b".to_string()]).is_err());
    }
}
