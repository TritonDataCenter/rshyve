// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The program a zone's init becomes.
//!
//! It is the platform's rshyve unless the zone configuration names
//! another with the `rshyve-path` attr, which lets a node run a newer
//! rshyve without a new platform image. Only the global zone can change
//! the zone configuration, and the file has to be on a file system the
//! zone has read-only: a guest that broke into its hypervisor must not
//! be able to replace it, or to choose what the next zone boot runs. A
//! reset of the guest is not a zone boot. Init then reads the argument
//! file again, which root in the zone can write.

use std::path::Path;

use anyhow::{bail, Context, Result};
use rustix::fs::{accessat, statat, Access, AtFlags, FileType};

use crate::zonecfg::ZoneCfg;
use crate::zonefs;

pub const RSHYVE: &str = "/usr/sbin/rshyve";

/// The path, as the zone sees it, of the program to run.
pub fn path(cfg: &ZoneCfg) -> Result<String> {
    match cfg.attr("rshyve-path") {
        None => Ok(RSHYVE.to_string()),
        Some(p) if p.starts_with('/') && !p.contains('\0') => Ok(p.to_string()),
        Some(p) => bail!("rshyve-path '{p}' is not an absolute path"),
    }
}

/// Check that `path` may be run as the zone's hypervisor.
///
/// Init is the first process in the zone, so nothing can change what
/// the path names between this check and the exec that follows it.
pub fn check(path: &str) -> Result<()> {
    check_under(Path::new("/"), path)
}

/// [`check`] with the zone root at `root`.
///
/// No component may be a symlink. The zone root keeps what an earlier
/// boot's hypervisor process wrote, and a link there could send the
/// path to a program other than the one the configuration means.
fn check_under(root: &Path, path: &str) -> Result<()> {
    let names: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let Some((leaf, dirs)) = names.split_last() else {
        bail!("{path} names no file");
    };
    if names.iter().any(|c| *c == "." || *c == "..") {
        bail!("{path} is not a plain path");
    }
    let mut dir = zonefs::open_dir(root)?;
    for name in dirs {
        dir = zonefs::open_subdir(&dir, name)
            .with_context(|| format!("cannot use {path}"))?;
    }
    let st = statat(&dir, *leaf, AtFlags::SYMLINK_NOFOLLOW)
        .with_context(|| format!("cannot use {path}"))?;
    if FileType::from_raw_mode(st.st_mode as _) != FileType::RegularFile {
        bail!("{path} is not a regular file");
    }
    if st.st_mode & 0o111 == 0 {
        bail!("{path} is not executable");
    }
    // Only a read-only file system answers a write-access check with
    // EROFS. statvfs would not do: a read-only lofs mount reports the
    // flags of the file system under it.
    match accessat(&dir, *leaf, Access::WRITE_OK, AtFlags::empty()) {
        Err(rustix::io::Errno::ROFS) => Ok(()),
        _ => bail!(
            "{path} is not on a file system the zone has read-only; mount \
             the directory that holds it read-only in the zone"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn cfg(vars: &[(&str, &str)]) -> ZoneCfg {
        ZoneCfg::from_vars(
            vars.iter().map(|(k, v)| (format!("_ZONECFG_{k}"), *v)),
        )
    }

    #[test]
    fn the_platform_rshyve_is_the_default() {
        assert_eq!(path(&cfg(&[])).unwrap(), "/usr/sbin/rshyve");
        assert_eq!(
            path(&cfg(&[("attr_rshyve_path", "/rt/rshyve")])).unwrap(),
            "/rt/rshyve"
        );
        assert!(path(&cfg(&[("attr_rshyve_path", "rt/rshyve")])).is_err());
    }

    fn program(dir: &Path, mode: u32) {
        let bin = dir.join("rshyve");
        std::fs::write(&bin, b"\x7fELF").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(mode))
            .unwrap();
    }

    #[test]
    fn a_missing_program_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        assert!(check_under(root.path(), "/rt/rshyve").is_err());
        assert!(check_under(root.path(), "/").is_err());
        assert!(check_under(root.path(), "/rt/../rshyve").is_err());
    }

    #[test]
    fn a_program_the_zone_could_have_written_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("rt")).unwrap();
        program(&root.path().join("rt"), 0o755);
        let err = check_under(root.path(), "/rt/rshyve").unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
    }

    #[test]
    fn a_symlink_anywhere_in_the_path_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        program(&real, 0o755);
        std::os::unix::fs::symlink(&real, root.path().join("rt")).unwrap();
        let err = check_under(root.path(), "/rt/rshyve").unwrap_err();
        assert!(!err.to_string().contains("read-only"), "{err}");

        std::os::unix::fs::symlink(real.join("rshyve"), real.join("link"))
            .unwrap();
        let err = check_under(root.path(), "/real/link").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn a_directory_or_a_file_without_exec_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("rt")).unwrap();
        let err = check_under(root.path(), "/rt").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");

        program(&root.path().join("rt"), 0o644);
        let err = check_under(root.path(), "/rt/rshyve").unwrap_err();
        assert!(err.to_string().contains("not executable"), "{err}");
    }
}
