// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Test support shared by the workspace's crates.
//!
//! This is a dev-dependency, never a dependency. A `#[cfg(test)]` item
//! does not exist when its crate is built as a dependency, and a cargo
//! feature here would unify into a release graph.
//!
//! Each crate that uses it lists `vmm_devices_testsupport.workspace = true`
//! in its own `[dev-dependencies]`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// The longest `TMPDIR` that leaves room for a socket below it.
///
/// `sun_path` holds 108 bytes on illumos and Linux and 104 on macOS and
/// the BSDs, with the NUL. The MantaBlock engine test adds the most, 57:
/// `/.tmpXXXXXX/any/<uuid>.sock`.
const SOCKET_ROOT_MAX: usize = 104 - 1 - 57;

/// Where a test makes the directory for a Unix socket: `TMPDIR`, or
/// `/tmp` when a packaging build gives a `TMPDIR` too long to bind under.
///
/// Pass it to `tempfile::tempdir_in`. A test with no socket keeps
/// `TMPDIR`, which can name the filesystem that the test needs.
pub fn socket_root() -> PathBuf {
    short_root(std::env::temp_dir())
}

fn short_root(dir: PathBuf) -> PathBuf {
    // A socket can be bound by the path with its links resolved.
    let resolved = dir.canonicalize().unwrap_or_else(|_| dir.clone());
    let len = |path: &PathBuf| path.as_os_str().len();
    if len(&dir).max(len(&resolved)) <= SOCKET_ROOT_MAX {
        dir
    } else {
        PathBuf::from("/tmp")
    }
}

/// Deadline that [`assert_query_non_blocking`] enforces.
///
/// A device whose query is slower but still non-blocking must say why
/// before it loosens this.
pub const QUERY_BUDGET: Duration = Duration::from_millis(250);

/// Run `query` on another thread and panic if it misses [`QUERY_BUDGET`].
///
/// This is the only automated guard on the rule that `is_quiesced` must
/// not block. A device that waits inside that method makes the caller's
/// teardown deadline unenforceable.
///
/// It takes a closure, not a `&Arc<dyn Lifecycle>`. Naming `Lifecycle`
/// needs a dependency on the device crate. The callers are
/// `#[cfg(test)]` modules inside that crate, so the trait object would
/// come from a second copy of it and fail to typecheck.
///
/// Returns the value the worker thread observed, so the caller need not
/// query the device a second time.
pub fn assert_query_non_blocking<F>(query: F) -> bool
where
    F: FnOnce() -> bool + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // After the budget expires the receiver is gone. A panic in a
        // detached worker only adds noise.
        let _ = tx.send(query());
    });
    rx.recv_timeout(QUERY_BUDGET)
        .expect("is_quiesced must not block")
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn returns_the_value_the_worker_observed() {
        let flag = Arc::new(AtomicBool::new(false));

        let probe = Arc::clone(&flag);
        assert!(!assert_query_non_blocking(
            move || probe.load(Ordering::Acquire)
        ));

        flag.store(true, Ordering::Release);
        let probe = Arc::clone(&flag);
        assert!(assert_query_non_blocking(
            move || probe.load(Ordering::Acquire)
        ));
    }

    #[test]
    fn a_root_too_long_for_a_socket_gives_way_to_tmp() {
        let name = "/.tmpXXXXXX/any/00000000-0000-0000-0000-000000000000.sock";
        let longest = PathBuf::from("/x".repeat(SOCKET_ROOT_MAX / 2));
        assert_eq!(longest.as_os_str().len() + name.len(), 104 - 1);
        assert_eq!(short_root(longest.clone()), longest);
        assert_eq!(short_root(longest.join("x")), PathBuf::from("/tmp"));
    }

    #[test]
    #[should_panic(expected = "is_quiesced must not block")]
    fn a_query_that_blocks_past_the_budget_panics() {
        assert_query_non_blocking(|| {
            thread::sleep(QUERY_BUDGET * 4);
            true
        });
    }
}
