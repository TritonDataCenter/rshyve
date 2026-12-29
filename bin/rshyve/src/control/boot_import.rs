// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The run state of a `--migrate-listen` import.
//!
//! The import runs before the VM controller exists, but a stop has to
//! cancel it and a failure has to say what it left, as they do for a
//! `migrate-dest`. So it uses the same [`RunControl`]. The guest never
//! ran here and its pause is the kernel's, not this one's, so the pause
//! steps have nothing to do.
//!
//! A failed import ends the process, unlike a failed `migrate-dest`.
//! The orchestrator gives the guest back to a source only once this
//! side is gone, and an exit is the one proof it has of that.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use slog::{info, Logger};
use vmm_migrate::destination::{run_destination, DestConfig, DestHooks};
use vmm_migrate::{MigrationPhase, MigrationStatus, VmPauseFn};

use super::migrate::{accept_one, connect_unix_patient, shut_on_stop};
use super::protocol::{Command, Response};
use super::run_state::{
    RunControl, StopFailure, CHANGE_IN_PROGRESS, STOP_OWNS_VM, STOP_WAIT,
};
use super::VmRunState;

const IMPORT_RUNNING: &str =
    "the migration import runs; only status, migrate-status and stop are \
     served until the guest starts";

/// An import that a stop can cancel.
pub(crate) struct BootImport {
    run: RunControl,
    status: Arc<Mutex<MigrationStatus>>,
    /// A disk did not attach after the commit. Set before the import
    /// returns, so the status stops saying that this VM holds the guest
    /// before the process exits.
    attach_gave_up: AtomicBool,
    /// The import failed, so the process is about to exit.
    failed: AtomicBool,
    /// The pause is released, and the source is told next. Written under
    /// the run state's lock, which a stop takes too.
    released: AtomicBool,
}

/// The migration's view of [`BootImport`].
struct ImportGate(Arc<BootImport>);

impl vmm_migrate::StopGate for ImportGate {
    fn cancelled(&self) -> bool {
        self.0.run.cancelled()
    }

    fn commit(&self) -> Result<(), vmm_migrate::codec::MigrateError> {
        if self.0.run.commit() {
            Ok(())
        } else {
            Err(vmm_migrate::cancelled())
        }
    }

    fn on_stop(&self, shut: Box<dyn FnOnce() + Send>) {
        self.0.run.on_stop(shut);
    }
}

/// The pause steps of an import whose guest has never run.
fn nothing() -> io::Result<()> {
    Ok(())
}

impl BootImport {
    pub(crate) fn new() -> Result<Arc<Self>, String> {
        let run = RunControl::with_topology(
            VmRunState::Paused,
            vmm_machine::TopologyLock::default(),
        );
        run.admit_import(|| None)?;
        Ok(Arc::new(Self {
            run,
            status: Arc::default(),
            attach_gave_up: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            released: AtomicBool::new(false),
        }))
    }

    pub(crate) fn gate(self: &Arc<Self>) -> Box<dyn vmm_migrate::StopGate> {
        Box::new(ImportGate(Arc::clone(self)))
    }

    /// `devices`, then `resume`, refused once a stop owns the VM.
    ///
    /// The destination tells the source that the guest runs only after
    /// this. Refused, the source stays paused and can take it back. The
    /// devices start under the same lock as the VM, because one that ran
    /// for a guest the source gets back would submit its queued requests
    /// here too.
    pub(crate) fn resume_vm(
        self: &Arc<Self>,
        devices: impl Fn() + Send + 'static,
        resume: VmPauseFn,
    ) -> VmPauseFn {
        let import = Arc::clone(self);
        Box::new(move || {
            let release = || {
                devices();
                resume()?;
                import.released.store(true, Ordering::Release);
                Ok(())
            };
            import.run.release_migration(release, || true).map_err(|e| {
                e.unwrap_or_else(|| io::Error::other(STOP_OWNS_VM))
            })
        })
    }

    /// Refuse the next disk once a stop owns the VM.
    pub(crate) fn not_stopped(&self) -> Result<(), String> {
        if self.run.get() == VmRunState::Stopping {
            return Err(STOP_OWNS_VM.to_string());
        }
        Ok(())
    }

    pub(crate) fn attach_gave_up(&self) {
        self.attach_gave_up.store(true, Ordering::Release);
    }

    /// Take the guest from the source at `listen`: a Unix socket the
    /// agent listens on, or a TCP address to bind.
    ///
    /// `Ok` when the guest may start here.
    pub(crate) fn take_guest(
        &self,
        listen: &str,
        hdl: Arc<vmm_core::hdl::VmmHdl>,
        memctx: &vmm_core::mem::MemCtx,
        config: DestConfig,
        hooks: DestHooks,
        log: &Logger,
    ) -> anyhow::Result<()> {
        let status = Arc::clone(&self.status);
        // One driver over either stream. A Unix socket is the only kind
        // that works inside a bhyve zone, where /dev/poll is
        // unavailable; the GZ agent bridges it to the peer.
        let result = if listen.starts_with('/') || listen.ends_with(".sock") {
            info!(log, "connecting to migration socket"; "path" => listen);
            connect_unix_patient(&self.run, Path::new(listen), log).and_then(
                |stream| {
                    run_destination(
                        stream, hdl, memctx, config, hooks, status, log,
                    )
                    .map_err(|e| e.to_string())
                },
            )
        } else {
            accept_one(listen, || self.run.cancelled(), log)
                .and_then(|stream| {
                    shut_on_stop(&self.run, stream, log)
                        .map_err(|e| e.to_string())
                })
                .and_then(|stream| {
                    run_destination(
                        stream, hdl, memctx, config, hooks, status, log,
                    )
                    .map_err(|e| e.to_string())
                })
        };
        self.end(result)
    }

    /// Close the import, and say what a failed one left behind.
    fn end(&self, result: Result<(), String>) -> anyhow::Result<()> {
        let Err(why) = result else {
            if self.run.end_migration(nothing)? {
                return Ok(());
            }
            anyhow::bail!("a stop arrived during the migration import");
        };
        self.failed.store(true, Ordering::Release);
        let confirmed = self.phase() == MigrationPhase::Committed;
        let by = if self.run.fail_import(confirmed, nothing)? {
            ""
        } else {
            "a stop ended it "
        };
        let left = match self.run.import_left(confirmed) {
            VmRunState::ImportInDoubt => {
                "in doubt: this VM said it was ready and never heard the \
                 source commit. The guest did not run here. If the source \
                 is paused in migrating, send it migrate-resume-source"
            }
            VmRunState::ImportCommitted => {
                "after the source committed. The guest did not run here. \
                 The source still holds it, paused: send it \
                 migrate-resume-source"
            }
            _ => {
                "before this VM was ready, so the source keeps the guest. If \
                 it is paused in migrating, send it migrate-resume-source"
            }
        };
        anyhow::bail!("migration import failed: {by}{left}: {why}")
    }

    fn phase(&self) -> MigrationPhase {
        self.status
            .lock()
            .map_or(MigrationPhase::Error, |s| s.phase)
    }

    #[cfg(test)]
    pub(super) fn set_phase(&self, phase: MigrationPhase) {
        self.status.lock().expect("status").phase = phase;
    }

    /// Answer one control request.
    ///
    /// `import-committed` once the source committed: the guest is here
    /// and waits for its ring disks. The target agent reports the import
    /// to the orchestrator on that answer, so a commit this side cannot
    /// make good on is not called one.
    pub(super) fn answer(&self, cmd: &Command) -> Response {
        match cmd {
            Command::Status | Command::MigrateStatus => {
                let gave_up = self.attach_gave_up.load(Ordering::Acquire);
                let phase = if gave_up {
                    MigrationPhase::Error
                } else {
                    self.phase()
                };
                let failed = self.failed.load(Ordering::Acquire);
                let mut r = Response::in_state(match self.run.get() {
                    // It failed, and this process is about to exit.
                    VmRunState::ImportCommitted => VmRunState::ImportFailed,
                    VmRunState::Running if failed => VmRunState::ImportFailed,
                    // `Running` once the import is over. The vCPUs have
                    // not started yet, and a client that kept its
                    // connection still asks here.
                    VmRunState::Migrating | VmRunState::Running
                        if phase == MigrationPhase::Committed =>
                    {
                        VmRunState::ImportCommitted
                    }
                    state => state,
                });
                r.migrate_phase = Some(phase.to_string());
                r
            }
            Command::Stop => self.stop(),
            _ => Response::err(IMPORT_RUNNING),
        }
    }

    /// Before this VM said it was ready, a stop cancels the import and
    /// the source keeps the guest. After that the source may have
    /// committed, so the handover finishes first and the guest does not
    /// start. Once the pause is released the source is told that the
    /// guest runs here, and a stop would lose it: that one is refused
    /// until the guest has started.
    fn stop(&self) -> Response {
        let running = |state| {
            matches!(state, VmRunState::Migrating | VmRunState::Stopping)
                && !self.released.load(Ordering::Acquire)
        };
        match self
            .run
            .stop_from(STOP_WAIT, running, nothing, nothing, nothing)
        {
            Ok(()) => Response::in_state(VmRunState::Stopping),
            Err(StopFailure::Busy) => Response::err(CHANGE_IN_PROGRESS),
            Err(_) => Response::err(
                "the import has ended; retry when the guest has started",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import() -> Arc<BootImport> {
        BootImport::new().expect("a fresh import")
    }

    fn state(import: &BootImport) -> VmRunState {
        import.answer(&Command::Status).state.expect("a state")
    }

    fn failed(import: &BootImport) -> String {
        import
            .end(Err("the stream closed".to_string()))
            .expect_err("a failed import")
            .to_string()
    }

    #[test]
    fn the_state_is_import_committed_only_after_the_source_commit() {
        let import = import();
        for phase in [
            MigrationPhase::Sync,
            MigrationPhase::RamPushPrePause,
            MigrationPhase::DeviceState,
            MigrationPhase::Finish,
        ] {
            import.set_phase(phase);
            assert_eq!(state(&import), VmRunState::Migrating, "{phase}");
        }
        import.set_phase(MigrationPhase::Committed);
        assert_eq!(state(&import), VmRunState::ImportCommitted);
        // The agent must not make this host the home of the disks now.
        import.attach_gave_up();
        assert_eq!(state(&import), VmRunState::Migrating);
    }

    /// The exact line the target agent reads; its tests hold the same.
    #[test]
    fn the_committed_answer_is_this_line() {
        let import = import();
        import.set_phase(MigrationPhase::Committed);
        let r = import.answer(&Command::Status);
        assert_eq!(
            serde_json::to_string(&r).expect("json"),
            r#"{"success":true,"state":"import-committed","migrate_phase":"committed"}"#
        );
    }

    #[test]
    fn only_status_and_stop_run_during_the_import() {
        for cmd in [Command::Pause, Command::MigrateResumeSource] {
            let r = import().answer(&cmd);
            assert!(!r.success);
            assert_eq!(r.state, None);
        }
    }

    /// The source is quiet or never came, so only the stop can end this.
    #[test]
    fn a_stop_cancels_an_import_that_waits_for_its_source() {
        let import = import();
        let waiting = Arc::clone(&import);
        let log = Logger::root(slog::Discard, slog::o!());
        let wait = std::thread::spawn(move || {
            accept_one("127.0.0.1:0", || waiting.run.cancelled(), &log)
        });
        assert_eq!(
            import.answer(&Command::Stop).state,
            Some(VmRunState::Stopping)
        );
        let why = wait.join().expect("join").expect_err("cancelled");
        let error = import.end(Err(why)).expect_err("a stop").to_string();
        assert!(error.contains("a stop ended it"), "{error}");
        assert!(error.contains("the source keeps the guest"), "{error}");
    }

    #[test]
    fn a_stop_shuts_the_stream_and_blocks_the_commit() {
        let import = import();
        let shut = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&shut);
        import.gate().on_stop(Box::new(move || {
            seen.store(true, Ordering::Release);
        }));
        assert!(import.answer(&Command::Stop).success);
        assert!(shut.load(Ordering::Acquire));
        assert!(import.gate().commit().is_err());
    }

    /// Stand-ins for the devices and the kernel's resume, and whether
    /// they ran.
    fn resume_vm(import: &Arc<BootImport>) -> (VmPauseFn, Arc<AtomicBool>) {
        let ran = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&ran);
        let devices = Arc::clone(&ran);
        let hook = import.resume_vm(
            move || devices.store(true, Ordering::Release),
            Box::new(move || {
                assert!(seen.load(Ordering::Acquire), "the devices run first");
                Ok(())
            }),
        );
        (hook, ran)
    }

    /// The source may have let go of the guest already, so the handover
    /// runs on, up to the resume. The source never hears that the guest
    /// started, and keeps it.
    #[test]
    fn a_stop_after_the_commit_leaves_the_guest_with_its_source() {
        let import = import();
        let (resume, ran) = resume_vm(&import);
        import.gate().commit().expect("nothing cancelled it");
        import.not_stopped().expect("nothing stopped it yet");
        assert!(import.answer(&Command::Stop).success);
        assert!(!import.gate().cancelled());
        import.not_stopped().expect_err("no disk is attached now");
        import.set_phase(MigrationPhase::Committed);

        let why = resume().expect_err("a stop owns the VM").to_string();
        assert!(!ran.load(Ordering::Acquire), "the guest was let go");
        let error = import.end(Err(why)).expect_err("stopped").to_string();
        assert!(error.contains("a stop ended it"), "{error}");
        assert!(error.contains("migrate-resume-source"), "{error}");
    }

    /// The last message to the source failed, so the process exits.
    #[test]
    fn an_import_that_failed_at_the_end_is_not_called_committed() {
        let import = import();
        let (resume, _) = resume_vm(&import);
        import.gate().commit().expect("commit");
        import.set_phase(MigrationPhase::Committed);
        resume().expect("nothing stopped it");
        let error = failed(&import);
        assert!(error.contains("migrate-resume-source"), "{error}");
        assert_eq!(state(&import), VmRunState::ImportFailed);
    }

    /// The source hears next that the guest runs here, and lets go.
    #[test]
    fn a_stop_after_the_resume_waits_for_the_guest_to_start() {
        let import = import();
        let (resume, _) = resume_vm(&import);
        import.gate().commit().expect("commit");
        resume().expect("nothing stopped it");
        let refused = import.answer(&Command::Stop);
        assert!(!refused.success);
        assert!(refused.error.expect("why").contains("retry"));
        import.end(Ok(())).expect("the guest starts");
    }

    /// The agent reads anything else as an import that has not landed.
    #[test]
    fn an_import_that_worked_stays_committed_until_the_vcpus_run() {
        let import = import();
        let (resume, ran) = resume_vm(&import);
        import.gate().commit().expect("commit");
        import.set_phase(MigrationPhase::Committed);
        resume().expect("nothing stopped it");
        assert!(ran.load(Ordering::Acquire));
        assert_eq!(state(&import), VmRunState::ImportCommitted);
        import.end(Ok(())).expect("the guest may start");
        assert_eq!(state(&import), VmRunState::ImportCommitted);
    }

    #[test]
    fn a_failure_says_who_holds_the_guest() {
        let early = import();
        assert!(failed(&early).contains("the source keeps the guest"));
        assert_eq!(state(&early), VmRunState::ImportFailed);

        let doubt = import();
        doubt.gate().commit().expect("commit");
        assert!(failed(&doubt).contains("in doubt"));
        assert_eq!(state(&doubt), VmRunState::ImportInDoubt);

        let late = import();
        late.gate().commit().expect("commit");
        late.set_phase(MigrationPhase::Committed);
        assert!(failed(&late).contains("after the source committed"));
        // Never `import-committed`: the process exits and nothing runs.
        assert_eq!(state(&late), VmRunState::ImportFailed);
    }

    /// The control socket that takes over serves the next stop.
    #[test]
    fn a_stop_after_the_import_ended_is_refused() {
        let import = import();
        let (resume, _) = resume_vm(&import);
        resume().expect("nothing stopped it");
        import.end(Ok(())).expect("the guest may start");
        assert!(!import.answer(&Command::Stop).success);
    }
}
