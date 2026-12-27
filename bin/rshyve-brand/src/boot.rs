// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The boot hook: leave the rshyve command line where the zone's init
//! will find it.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use rustix::fs::{openat, Mode, OFlags};

use crate::{cmdfile, zonefs};

/// Write each file, a path in [`cmdfile::DIR`] with its content, under
/// `zonepath/root`.
fn write_files(zonepath: &Path, files: &[(&str, &[u8])]) -> Result<()> {
    let mut dir = zonefs::open_dir(&zonepath.join("root"))?;
    let (parents, leaf) = cmdfile::DIR
        .rsplit_once('/')
        .expect("the argument directory has a parent");
    for component in parents.split('/') {
        dir = zonefs::open_subdir(&dir, component)?;
    }
    let dir = zonefs::ensure_subdir(&dir, leaf, 0o700)?;

    for (path, bytes) in files {
        let name = path.rsplit_once('/').map_or(*path, |(_, name)| name);
        let fd = openat(
            &dir,
            name,
            OFlags::WRONLY
                | OFlags::CREATE
                | OFlags::EXCL
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .with_context(|| format!("cannot create {path} in the zone"))?;
        std::fs::File::from(fd)
            .write_all(bytes)
            .with_context(|| format!("cannot write {path}"))?;
    }
    Ok(())
}

#[cfg(target_os = "illumos")]
pub fn run(
    zone: &str,
    zonepath: &str,
    cfg: &crate::zonecfg::ZoneCfg,
) -> Result<()> {
    crate::sys::restart_init_on_exit_0(zone)?;
    let uname = rustix::system::uname();
    let program = crate::program::path(cfg)?;
    let firmware = match cfg.attr("bootrom") {
        Some("uefi") => crate::firmware::prepare(Path::new(zonepath))?,
        _ => None,
    };
    let args = crate::argv::build(
        cfg,
        zone,
        &uname.version().to_string_lossy(),
        firmware.as_ref(),
    )?;
    if program == crate::program::RSHYVE {
        crate::argv::check(&args)?;
    }
    // The program first, then its arguments.
    let mut words = vec![program];
    words.extend(args);
    let argv = cmdfile::encode(&words)?;
    let mut files = vec![(cmdfile::FILE, argv.as_slice())];
    let password = crate::argv::vnc_password(cfg)?;
    if let Some(password) = &password {
        files.push((cmdfile::VNC_PASSWORD, password.as_bytes()));
    }
    write_files(Path::new(zonepath), &files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("root/var/run")).unwrap();
        dir
    }

    fn write_args(zonepath: &Path, bytes: &[u8]) -> Result<()> {
        write_files(zonepath, &[(cmdfile::FILE, bytes)])
    }

    #[test]
    fn the_file_lands_in_the_zone_with_owner_only_access() {
        use std::os::unix::fs::PermissionsExt;
        let zone = zone_tree();
        write_args(zone.path(), b"rshyve\0-H\0").unwrap();
        let file = zone.path().join("root").join(cmdfile::FILE);
        assert_eq!(std::fs::read(&file).unwrap(), b"rshyve\0-H\0");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_password_file_is_next_to_the_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let zone = zone_tree();
        write_files(
            zone.path(),
            &[(cmdfile::FILE, b"a\0"), (cmdfile::VNC_PASSWORD, b"a,w=1")],
        )
        .unwrap();
        let file = zone.path().join("root").join(cmdfile::VNC_PASSWORD);
        assert_eq!(std::fs::read(&file).unwrap(), b"a,w=1");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn an_existing_file_is_not_overwritten() {
        let zone = zone_tree();
        write_args(zone.path(), b"a\0").unwrap();
        assert!(write_args(zone.path(), b"b\0").is_err());
    }

    #[test]
    fn a_symlink_on_the_way_is_refused() {
        let zone = zone_tree();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("run")).unwrap();
        std::fs::remove_dir_all(zone.path().join("root/var")).unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            zone.path().join("root/var"),
        )
        .unwrap();
        assert!(write_args(zone.path(), b"a\0").is_err());
        assert!(!outside.path().join("run/rshyve").exists());

        let zone = zone_tree();
        std::os::unix::fs::symlink(
            outside.path().join("run"),
            zone.path().join("root/var/run/rshyve"),
        )
        .unwrap();
        assert!(write_args(zone.path(), b"a\0").is_err());
        assert!(!outside.path().join("run/argv").exists());
    }
}
