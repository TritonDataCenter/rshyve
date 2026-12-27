// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Directories under a zonepath, reached without following symlinks.
//!
//! The hooks run as root in the global zone, and the zone can write to
//! its own root. A symlink the zone left there must not send a hook's
//! mkdir, chmod or file creation somewhere else on the host.

use std::os::fd::OwnedFd;
use std::path::Path;

use anyhow::{Context, Result};
use rustix::fs::{fchmod, mkdirat, open, openat, Mode, OFlags};

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Open the directory `base`, whose own last component must not be a
/// symlink.
pub fn open_dir(base: &Path) -> Result<OwnedFd> {
    open(base, dir_flags(), Mode::empty())
        .with_context(|| format!("cannot open directory {}", base.display()))
}

/// Open `name`, one component, under `dir`.
pub fn open_subdir(dir: &OwnedFd, name: &str) -> Result<OwnedFd> {
    openat(dir, name, dir_flags(), Mode::empty())
        .with_context(|| format!("cannot open directory {name}"))
}

/// Create `name` under `dir` if it is missing, set its mode, and open
/// it. Anything there that is not a real directory is an error.
pub fn ensure_subdir(
    dir: &OwnedFd,
    name: &str,
    mode: rustix::fs::RawMode,
) -> Result<OwnedFd> {
    match mkdirat(dir, name, Mode::from_raw_mode(mode)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("cannot create directory {name}"))
        }
    }
    let fd = open_subdir(dir, name)?;
    // mkdirat applied the umask, and an existing directory keeps the
    // mode it had.
    fchmod(&fd, Mode::from_raw_mode(mode))
        .with_context(|| format!("cannot set the mode of {name}"))?;
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_directory_is_created_or_adopted_with_the_mode_asked_for() {
        let base = tempfile::tempdir().unwrap();
        let dir = open_dir(base.path()).unwrap();
        ensure_subdir(&dir, "tmp", 0o1777).unwrap();
        assert_eq!(mode_of(&base.path().join("tmp")), 0o1777);

        std::fs::create_dir(base.path().join("old")).unwrap();
        ensure_subdir(&dir, "old", 0o700).unwrap();
        assert_eq!(mode_of(&base.path().join("old")), 0o700);
    }

    #[test]
    fn a_symlink_is_neither_followed_nor_chmodded() {
        let base = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            target.path(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        symlink(target.path(), base.path().join("tmp")).unwrap();
        let dir = open_dir(base.path()).unwrap();
        assert!(ensure_subdir(&dir, "tmp", 0o1777).is_err());
        assert!(open_subdir(&dir, "tmp").is_err());
        assert_eq!(mode_of(target.path()), 0o700);

        symlink(target.path(), base.path().join("link")).unwrap();
        assert!(open_dir(&base.path().join("link")).is_err());
    }

    #[test]
    fn a_file_in_the_way_is_an_error() {
        let base = tempfile::tempdir().unwrap();
        std::fs::write(base.path().join("tmp"), b"").unwrap();
        let dir = open_dir(base.path()).unwrap();
        assert!(ensure_subdir(&dir, "tmp", 0o1777).is_err());
    }
}
