// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A disk backing file or zvol that a migration destination opens only
//! after the commit.
//!
//! The orchestrator sends the last zfs increment into the destination's
//! zvol at the cutover gate, while the destination VMM already runs. A
//! zvol that is open refuses that receive with "dataset is busy".

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use super::{open_disk, store_len, DiskOptions, DiskSync};

const FIRST_BACKOFF: Duration = Duration::from_millis(20);
const MAX_BACKOFF: Duration = Duration::from_millis(500);

enum Store {
    /// Not open yet.
    Deferred,
    Open(Arc<DiskSync>),
    /// Given up by [`BackingDisk::close`]. It never opens again.
    Closed,
}

/// A disk backing store, open now or opened by [`Self::attach`].
pub struct BackingDisk {
    path: PathBuf,
    read_only: bool,
    /// In bytes. The guest sees this size before the store is open, so
    /// the store must have it when it opens.
    capacity: u64,
    can_discard: bool,
    store: RwLock<Store>,
    /// Two attaches must not both open the store.
    opening: Mutex<()>,
    log: slog::Logger,
}

impl BackingDisk {
    /// [`Self::deferred`] for a migration destination, else
    /// [`Self::open`].
    pub fn new(
        path: &Path,
        options: DiskOptions,
        defer_open: bool,
        log: &slog::Logger,
    ) -> io::Result<Self> {
        if defer_open {
            Self::deferred(path, options, log)
        } else {
            Self::open(path, options, log)
        }
    }

    /// Open the store now, as every VM that is not a migration
    /// destination does.
    pub fn open(
        path: &Path,
        options: DiskOptions,
        log: &slog::Logger,
    ) -> io::Result<Self> {
        let file = open_disk(path, options.read_only)?;
        let capacity = store_len(&file)?;
        let disk = DiskSync::new(Arc::new(file), options, log)?;
        Ok(Self::with_disk(path, capacity, Arc::new(disk), log))
    }

    /// A store that is open already. For a caller that opened it itself.
    pub fn from_disk(
        disk: Arc<DiskSync>,
        log: &slog::Logger,
    ) -> io::Result<Self> {
        let capacity = store_len(disk.file())?;
        Ok(Self::with_disk(Path::new(""), capacity, disk, log))
    }

    fn with_disk(
        path: &Path,
        capacity: u64,
        disk: Arc<DiskSync>,
        log: &slog::Logger,
    ) -> Self {
        let read_only = matches!(disk.mode, super::Mode::ReadOnly);
        let can_discard = disk.can_discard();
        Self {
            path: path.to_path_buf(),
            read_only,
            capacity,
            can_discard,
            store: RwLock::new(Store::Open(disk)),
            opening: Mutex::new(()),
            log: log.clone(),
        }
    }

    /// Learn the size and close the store again. [`Self::attach`] opens
    /// it for the guest.
    ///
    /// The probe holds the store for one open and capability checks, at VMM
    /// start. The last increment comes later, at the gate. It opens in
    /// the mode the attach uses, so a store this process cannot write
    /// fails here, before the source gives the guest up.
    pub fn deferred(
        path: &Path,
        options: DiskOptions,
        log: &slog::Logger,
    ) -> io::Result<Self> {
        // open_disk also refuses a writable block node, which would
        // fail at the attach.
        let probe = Arc::new(open_disk(path, options.read_only)?);
        #[cfg(target_os = "illumos")]
        let can_discard = {
            use std::os::unix::fs::MetadataExt;
            let ops = super::Dkioc(Arc::clone(&probe));
            let (_, mode) = super::StoreKind::inspect(
                &probe,
                probe.metadata()?.mode(),
                options,
                &ops,
                log,
            );
            mode != super::DiscardMode::Disabled
        };
        #[cfg(not(target_os = "illumos"))]
        let can_discard = false;
        let capacity = store_len(&probe)?;
        drop(probe);
        slog::info!(log, "disk opens after the migration commits";
            "path" => %path.display(), "bytes" => capacity);
        Ok(Self {
            path: path.to_path_buf(),
            read_only: options.read_only,
            capacity,
            can_discard,
            store: RwLock::new(Store::Deferred),
            opening: Mutex::new(()),
            log: log.clone(),
        })
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Available before a deferred open, just like capacity.
    pub fn can_discard(&self) -> bool {
        self.can_discard
    }

    pub fn is_attached(&self) -> bool {
        matches!(*self.read(), Store::Open(_))
    }

    /// The open store, or `None` before [`Self::attach`] and after
    /// [`Self::close`].
    pub fn get(&self) -> Option<Arc<DiskSync>> {
        match &*self.read() {
            Store::Open(disk) => Some(Arc::clone(disk)),
            Store::Deferred | Store::Closed => None,
        }
    }

    /// Give the store up for good.
    ///
    /// The descriptor closes, and a zvol gets its write cache setting
    /// back, when the last clone from [`Self::get`] goes. A device that
    /// is halted calls this rather than wait for its own drop, because
    /// others can hold a reference to the device for longer.
    pub fn close(&self) {
        let old = std::mem::replace(
            &mut *self.store.write().unwrap_or_else(PoisonError::into_inner),
            Store::Closed,
        );
        // Out of the lock: this can be the last reference, and its drop
        // makes ioctls.
        drop(old);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Store> {
        self.store.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the store an attach opened, unless a close came first.
    fn install(&self, disk: DiskSync) -> io::Result<()> {
        let mut store =
            self.store.write().unwrap_or_else(PoisonError::into_inner);
        if matches!(*store, Store::Closed) {
            drop(store);
            return Err(closed());
        }
        *store = Store::Open(Arc::new(disk));
        Ok(())
    }

    /// Open the store, retrying a missing or busy node until `until`.
    /// A store whose size changed is refused at once: the guest already
    /// has the old size.
    pub fn attach(&self, until: Instant) -> io::Result<()> {
        let _one = self.opening.lock().unwrap_or_else(|e| e.into_inner());
        let mut backoff = FIRST_BACKOFF;
        let mut tries = 0u32;
        loop {
            // Before each try: a halt can close the disk in the wait
            // for a node, and must not find it opened later.
            match &*self.read() {
                Store::Open(_) => return Ok(()),
                Store::Closed => return Err(self.named(closed())),
                Store::Deferred => {}
            }
            tries += 1;
            let error = match self.open_checked() {
                Ok(disk) => {
                    self.install(disk).map_err(|e| self.named(e))?;
                    slog::info!(self.log, "disk opened for the guest";
                        "path" => %self.path.display(), "tries" => tries);
                    return Ok(());
                }
                Err(e) if !transient(&e) => return Err(self.named(e)),
                Err(e) => e,
            };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let error = io::Error::new(
                    error.kind(),
                    format!("{error} (after {tries} tries)"),
                );
                return Err(self.named(error));
            }
            vmm_core::thread::sleep(backoff.min(left));
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    fn open_checked(&self) -> io::Result<DiskSync> {
        let file = open_disk(&self.path, self.read_only)?;
        let now = store_len(&file)?;
        if now != self.capacity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{now} bytes; the guest has {} bytes", self.capacity),
            ));
        }
        // The guest keeps the capability published at probe time.
        let options = DiskOptions {
            read_only: self.read_only,
            nodelete: !self.can_discard,
        };
        let disk = DiskSync::new(Arc::new(file), options, &self.log)?;
        if self.can_discard && !disk.can_discard() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "disk lost discard support",
            ));
        }
        Ok(disk)
    }

    fn named(&self, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("open {}: {e}", self.path.display()))
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the disk was detached")
}

/// A zvol node can be missing or busy for a moment after a receive.
fn transient(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(
            libc::ENOENT
                | libc::ENXIO
                | libc::EBUSY
                | libc::EAGAIN
                | libc::EINTR
        )
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn log() -> slog::Logger {
        slog::Logger::root(slog::Discard, slog::o!())
    }

    fn image(bytes: usize) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("tempfile");
        f.write_all(&vec![0u8; bytes]).expect("fill");
        f
    }

    #[test]
    fn a_deferred_disk_holds_nothing_until_it_attaches() {
        let img = image(8192);
        let disk =
            BackingDisk::deferred(img.path(), DiskOptions::default(), &log())
                .expect("probe");
        assert_eq!(disk.capacity(), 8192);
        assert!(!disk.is_attached());
        assert!(disk.get().is_none());

        disk.attach(Instant::now()).expect("attach");
        assert!(disk.is_attached());
        // A second attach keeps the first open.
        let first = Arc::as_ptr(&disk.get().expect("open"));
        disk.attach(Instant::now()).expect("again");
        assert_eq!(Arc::as_ptr(&disk.get().expect("open")), first);
    }

    #[test]
    fn a_close_ends_an_attach_that_waits_for_its_node() {
        let img = image(4096);
        let disk =
            BackingDisk::new(img.path(), DiskOptions::default(), true, &log())
                .expect("disk");
        let away = img.path().with_extension("away");
        std::fs::rename(img.path(), &away).expect("take the node away");
        let e = std::thread::scope(|s| {
            let attach = s.spawn(|| {
                disk.attach(Instant::now() + Duration::from_secs(60))
            });
            std::thread::sleep(Duration::from_millis(50));
            assert!(!attach.is_finished(), "the attach did not wait");
            disk.close();
            attach.join().expect("join").expect_err("closed")
        });
        std::fs::rename(&away, img.path()).expect("put the node back");
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
    }

    #[test]
    fn a_closed_disk_lets_go_of_its_store_and_stays_closed() {
        let img = image(4096);
        for deferred in [false, true] {
            let disk = BackingDisk::new(
                img.path(),
                DiskOptions::default(),
                deferred,
                &log(),
            )
            .expect("disk");
            disk.attach(Instant::now()).expect("attach");
            let store = Arc::downgrade(&disk.get().expect("open"));

            disk.close();
            assert!(store.upgrade().is_none(), "the store is still open");
            assert!(!disk.is_attached());
            let e = disk.attach(Instant::now()).expect_err("closed for good");
            assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
            assert!(disk.get().is_none());
        }
    }

    #[test]
    fn a_store_the_attach_cannot_write_fails_the_probe() {
        // A directory opens for reading but never for writing, even for
        // root, so only a probe in the attach's mode sees it.
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(BackingDisk::deferred(
            dir.path(),
            DiskOptions::default(),
            &log()
        )
        .is_err());
    }

    #[test]
    fn a_missing_disk_fails_the_attach_and_a_retry_takes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("disk");
        std::fs::write(&path, vec![0u8; 4096]).expect("write");
        let disk = BackingDisk::deferred(&path, DiskOptions::default(), &log())
            .expect("probe");

        std::fs::remove_file(&path).expect("remove");
        let until = Instant::now() + Duration::from_millis(60);
        let e = disk.attach(until).expect_err("no node");
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert!(Instant::now() >= until, "a missing node is retried");
        assert!(!disk.is_attached());

        std::fs::write(&path, vec![0u8; 4096]).expect("write");
        disk.attach(Instant::now()).expect("the retry opens it");
        assert!(disk.is_attached());
    }

    #[test]
    fn a_disk_that_changed_size_is_refused_at_once() {
        let img = image(8192);
        let disk =
            BackingDisk::deferred(img.path(), DiskOptions::default(), &log())
                .expect("probe");
        img.as_file().set_len(4096).expect("shrink");

        let started = Instant::now();
        let e = disk
            .attach(started + Duration::from_secs(30))
            .expect_err("another size");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(started.elapsed() < Duration::from_secs(5), "not retried");
        assert!(!disk.is_attached());
    }

    #[test]
    fn an_open_disk_is_attached_from_the_start() {
        let img = image(4096);
        let disk =
            BackingDisk::open(img.path(), DiskOptions::default(), &log())
                .expect("open");
        assert!(disk.is_attached());
        assert_eq!(disk.capacity(), 4096);
    }

    #[test]
    fn nodelete_reaches_the_open_store_even_after_attach() {
        let img = image(4096);
        let opts = DiskOptions {
            nodelete: true,
            ..Default::default()
        };
        for deferred in [false, true] {
            let disk =
                BackingDisk::new(img.path(), opts, deferred, &log()).unwrap();
            assert!(!disk.can_discard());
            disk.attach(Instant::now()).unwrap();
            let store = disk.get().unwrap();
            assert!(!store.can_discard());
            assert_eq!(
                store
                    .discard(&[crate::blkdev::ByteRange::new(0, 512).unwrap()])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
        }
    }
}
