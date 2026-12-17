// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Reclaim complete guest sectors without changing adjacent data.

use super::{store_len, DiskSync, Mode};
use std::io;

#[cfg(target_os = "illumos")]
mod illumos;
#[cfg(target_os = "illumos")]
pub(super) use illumos::probe;

#[cfg(not(target_os = "illumos"))]
pub(super) fn probe(_: &std::sync::Arc<std::fs::File>) -> Option<Discard> {
    None
}

type Discard = fn(&std::fs::File, u64, u64) -> io::Result<()>;

impl DiskSync {
    fn discard_op(&self) -> Option<Discard> {
        if matches!(self.mode, Mode::ReadOnly) {
            return None;
        }
        probe(self.file())
    }

    /// Whether this writable disk supports freeing byte ranges.
    pub fn can_discard(&self) -> bool {
        self.discard_op().is_some()
    }

    /// Free (byte offset, byte length) pairs. A backend failure can leave
    /// preceding ranges freed. Invalid input changes nothing.
    pub fn discard(&self, ranges: &[(u64, u64)]) -> io::Result<()> {
        let free = self.discard_op().ok_or(io::ErrorKind::Unsupported)?;
        apply(ranges, store_len(self.file())?, |offset, len| {
            free(self.file(), offset, len)
        })
    }
}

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
        let disk = DiskSync::new(file, true, &log).unwrap();
        assert!(!disk.can_discard());
        assert_eq!(
            disk.discard(&[(0, 512)]).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
