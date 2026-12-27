// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The UEFI firmware of an rshyve zone.
//!
//! rshyve's own firmware is a code image every zone shares and a
//! variable store each zone owns. The store holds what the guest's
//! firmware writes (boot entries, Secure Boot keys) and belongs with
//! the vTPM state: one is of no use without the other, so both live in
//! the zone's `/var/db/rshyve`. The bhyve brand's ROM has no store.

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rustix::fs::{
    openat, renameat, statat, unlinkat, AtFlags, FileType, Mode, OFlags,
};

use crate::zonefs;

/// The code image. `/usr` is the same in the zone and the global zone.
pub const CODE: &str = "/usr/share/rshyve/uefi-code.fd";
/// The empty variable store a zone's own is copied from.
pub const VARS_TEMPLATE: &str = "/usr/share/rshyve/uefi-vars.fd";

const VARS_DIR: [&str; 3] = ["var", "db", "rshyve"];
const VARS_NAME: &str = "uefi-vars.fd";
const VARS_TMP: &str = "uefi-vars.fd.new";

/// What goes after `bootrom,` on the rshyve command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub code: String,
    /// The zone's variable store, as the zone sees it.
    pub vars: String,
}

/// Give the zone under `zonepath` rshyve's firmware. `None` when the
/// platform image does not have it; the zone then boots the bhyve
/// brand's ROM.
pub fn prepare(zonepath: &Path) -> Result<Option<Firmware>> {
    prepare_from(zonepath, Path::new(CODE), Path::new(VARS_TEMPLATE))
}

fn prepare_from(
    zonepath: &Path,
    code: &Path,
    template: &Path,
) -> Result<Option<Firmware>> {
    if !code.is_file() || !template.is_file() {
        return Ok(None);
    }
    let mut dir = zonefs::open_dir(&zonepath.join("root"))?;
    for name in VARS_DIR {
        dir = zonefs::ensure_subdir(&dir, name, 0o755)?;
    }
    match statat(&dir, VARS_NAME, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            if FileType::from_raw_mode(st.st_mode as _) != FileType::RegularFile
            {
                bail!("the zone's {VARS_NAME} is not a regular file");
            }
        }
        Err(rustix::io::Errno::NOENT) => {
            let bytes = std::fs::read(template).with_context(|| {
                format!("cannot read {}", template.display())
            })?;
            // Written under another name first: a store cut short by a
            // crash would be refused by rshyve at every later boot.
            match unlinkat(&dir, VARS_TMP, AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                Err(e) => return Err(e).context("cannot remove a stale store"),
            }
            let fd = openat(
                &dir,
                VARS_TMP,
                OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .context("cannot create the zone's variable store")?;
            let mut file = std::fs::File::from(fd);
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .context("cannot write the zone's variable store")?;
            renameat(&dir, VARS_TMP, &dir, VARS_NAME)
                .context("cannot put the zone's variable store in place")?;
        }
        Err(e) => {
            return Err(e).context("cannot look at the zone's variable store")
        }
    }
    Ok(Some(Firmware {
        code: code.display().to_string(),
        vars: format!("/{}/{VARS_NAME}", VARS_DIR.join("/")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        zone: tempfile::TempDir,
        fw: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let zone = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(zone.path().join("root/var")).unwrap();
            let fw = tempfile::tempdir().unwrap();
            std::fs::write(fw.path().join("code.fd"), b"code").unwrap();
            std::fs::write(fw.path().join("vars.fd"), b"empty store").unwrap();
            Self { zone, fw }
        }

        fn prepare(&self) -> Result<Option<Firmware>> {
            prepare_from(
                self.zone.path(),
                &self.fw.path().join("code.fd"),
                &self.fw.path().join("vars.fd"),
            )
        }

        fn store(&self) -> std::path::PathBuf {
            self.zone.path().join("root/var/db/rshyve/uefi-vars.fd")
        }
    }

    #[test]
    fn a_zone_gets_its_own_copy_of_the_store() {
        let f = Fixture::new();
        let fw = f.prepare().unwrap().unwrap();
        assert_eq!(fw.vars, "/var/db/rshyve/uefi-vars.fd");
        assert!(fw.code.ends_with("code.fd"));
        assert_eq!(std::fs::read(f.store()).unwrap(), b"empty store");
        let mode = std::fs::metadata(f.store()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!f.store().with_extension("fd.new").exists());
    }

    #[test]
    fn what_the_guest_wrote_is_kept() {
        let f = Fixture::new();
        f.prepare().unwrap();
        std::fs::write(f.store(), b"guest boot entries").unwrap();
        std::fs::write(f.fw.path().join("vars.fd"), b"a newer template")
            .unwrap();
        f.prepare().unwrap();
        assert_eq!(std::fs::read(f.store()).unwrap(), b"guest boot entries");
    }

    #[test]
    fn an_image_without_the_firmware_means_the_old_rom() {
        let f = Fixture::new();
        std::fs::remove_file(f.fw.path().join("vars.fd")).unwrap();
        assert_eq!(f.prepare().unwrap(), None);
        assert!(!f.zone.path().join("root/var/db").exists());
    }

    #[test]
    fn a_link_in_the_zone_is_not_followed() {
        let f = Fixture::new();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            f.zone.path().join("root/var/db"),
        )
        .unwrap();
        assert!(f.prepare().is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());

        let f = Fixture::new();
        std::fs::create_dir_all(f.store().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path().join("x"), f.store())
            .unwrap();
        assert!(f.prepare().is_err());
        assert!(!outside.path().join("x").exists());
    }

    #[test]
    fn a_store_left_half_written_is_replaced() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.store().parent().unwrap()).unwrap();
        std::fs::write(f.store().with_extension("fd.new"), b"half").unwrap();
        f.prepare().unwrap().unwrap();
        assert_eq!(std::fs::read(f.store()).unwrap(), b"empty store");
    }
}
