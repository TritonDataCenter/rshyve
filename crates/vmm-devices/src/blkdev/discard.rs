// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Reclaim complete guest sectors without changing adjacent data.

use super::DiskSync;
#[cfg(any(target_os = "illumos", test))]
use super::{unsupported, DiskOps, DiskOptions, StoreKind};
use std::io;

#[cfg(target_os = "illumos")]
mod illumos;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiscardMode {
    Disabled,
    #[cfg(target_os = "illumos")]
    ZfsFile,
    #[cfg(any(target_os = "illumos", test))]
    Zvol,
}

#[cfg(any(target_os = "illumos", test))]
impl DiscardMode {
    pub(super) fn probe(
        kind: StoreKind,
        options: DiskOptions,
        _file: &std::fs::File,
        ops: &dyn DiskOps,
        log: &slog::Logger,
    ) -> Self {
        if options.nodelete {
            return Self::Disabled;
        }
        let (mode, result) = match kind {
            StoreKind::Zvol => (Self::Zvol, ops.can_free()),
            #[cfg(target_os = "illumos")]
            StoreKind::File => (Self::ZfsFile, illumos::is_zfs(_file)),
            _ => return Self::Disabled,
        };
        match result {
            Ok(true) => mode,
            Err(e) if !unsupported(&e) => {
                slog::warn!(log, "could not probe disk discard support"; "error" => %e);
                Self::Disabled
            }
            _ => Self::Disabled,
        }
    }
}

impl DiskSync {
    /// Whether this writable disk supports freeing byte ranges.
    pub fn can_discard(&self) -> bool {
        self.discard != DiscardMode::Disabled
    }

    /// Free (byte offset, byte length) pairs. A backend failure can leave
    /// preceding ranges freed. Invalid input changes nothing.
    pub fn discard(&self, ranges: &[(u64, u64)]) -> io::Result<()> {
        #[cfg(target_os = "illumos")]
        {
            let free = match self.discard {
                DiscardMode::ZfsFile => illumos::freesp,
                DiscardMode::Zvol => {
                    use std::os::fd::AsFd;
                    // zvol can disable unmap at runtime. DKIOCFREE then silently succeeds.
                    if !super::dkioc_can_free(self.file().as_fd())? {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    illumos::unmap
                }
                DiscardMode::Disabled => {
                    return Err(io::ErrorKind::Unsupported.into())
                }
            };
            // The backing length may have changed since open.
            apply(ranges, super::store_len(self.file())?, |offset, len| {
                free(self.file(), offset, len)
            })
        }
        #[cfg(not(target_os = "illumos"))]
        {
            let _ = ranges;
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(any(target_os = "illumos", test))]
fn apply(
    ranges: &[(u64, u64)],
    capacity: u64,
    mut free: impl FnMut(u64, u64) -> io::Result<()>,
) -> io::Result<()> {
    for &(start, len) in ranges {
        if !(start | len).is_multiple_of(512)
            || start
                .checked_add(len)
                .is_none_or(|end| end > capacity || end > i64::MAX as u64)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    for &(start, len) in ranges {
        // A zero length in F_FREESP truncates the file at start.
        if len != 0 {
            free(start, len)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_tail_never_frees_the_head() {
        for bad in [
            (1, 512),
            (512, 1),
            (512, 1024),
            (u64::MAX - 511, 512),
            (1 << 63, 512),
        ] {
            let capacity = if bad.0 > 1024 { u64::MAX } else { 1024 };
            let err = apply(&[(0, 512), bad], capacity, |_, _| {
                panic!("premature free")
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn overlap_keeps_exact_bounds_and_empty_ranges_are_skipped() {
        let mut seen = vec![];
        apply(
            &[(512, 1024), (512, 0), (1024, 1024), (2048, 0)],
            2048,
            |s, l| {
                seen.push((s, l));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, [(512, 1024), (1024, 1024)]);
    }

    #[test]
    fn backend_error_stops_the_list() {
        let err = apply(&[(0, 512), (512, 512)], 1024, |s, _| {
            assert_eq!(s, 0);
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn read_only_disk_never_discards() {
        let log = slog::Logger::root(slog::Discard, slog::o!());
        let file = std::sync::Arc::new(tempfile::tempfile().unwrap());
        file.set_len(512).unwrap();
        let disk = DiskSync::new(
            file,
            DiskOptions {
                read_only: true,
                ..Default::default()
            },
            &log,
        )
        .unwrap();
        assert!(!disk.can_discard());
        assert_eq!(
            disk.discard(&[(0, 512)]).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
