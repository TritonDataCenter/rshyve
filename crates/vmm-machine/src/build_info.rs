// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a VMM binary says about its own build.
//!
//! `--version` prints it for an operator and `--version --json` for the
//! node agent. Both come from one [`BuildInfo`], so they cannot differ.

use std::io::{ErrorKind, Write};
use std::process::ExitCode;

use serde_json::{json, Value};

/// What a build without a commit reports in place of a stamp.
const UNSTAMPED: &str = "unstamped";

/// How much of the commit name the stamp carries.
const STAMP_REV_LEN: usize = 8;

/// The bhyve interface version this build was written against.
const VMM_INTERFACE: u32 = bhyve_api::ApiVersion::current() as u32;

/// The viona interface version this build was written against.
const VIONA_INTERFACE: u32 = viona_api::ApiVersion::current() as u32;

/// The illumos kernel interfaces a build was written against.
struct Kernel {
    vmm: u32,
    viona: u32,
}

/// FreeBSD's vmm has no interface version, and FreeBSD has no viona.
fn kernel_for(os: &str) -> Option<Kernel> {
    (os != "freebsd").then_some(Kernel {
        vmm: VMM_INTERFACE,
        viona: VIONA_INTERFACE,
    })
}

/// The values a binary's build script compiled in.
#[derive(Clone, Copy, Debug)]
pub struct BuildStamp {
    /// The commit name the build was given. Empty for an unstamped
    /// build.
    pub commit: &'static str,
    /// The tree held changes that no commit holds.
    pub dirty: bool,
    /// The commit time as `YYYYMMDDTHHMMSSZ`. Empty when unknown.
    pub time: &'static str,
}

/// The stamp of the binary being compiled.
///
/// A macro because the variables belong to the binary's package: only
/// its build script sets them, so only it can read them.
#[macro_export]
macro_rules! build_stamp {
    () => {
        $crate::build_info::BuildStamp {
            commit: env!("VMM_GIT_COMMIT"),
            dirty: !env!("VMM_BUILD_DIRTY").is_empty(),
            time: env!("VMM_BUILD_TIME"),
        }
    };
}

#[derive(Clone, Copy, Debug)]
pub struct BuildInfo {
    pub name: &'static str,
    pub version: &'static str,
    pub stamp: BuildStamp,
    /// Migration stream versions, newest first. Empty for a binary that
    /// does not migrate.
    pub migrate_protocols: &'static [&'static str],
}

fn known(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

impl BuildInfo {
    fn commit(&self) -> Option<&'static str> {
        known(self.stamp.commit)
    }

    /// `time-gcommit`, the form platform image stamps take.
    fn stamp_string(&self) -> String {
        let Some(commit) = self.commit() else {
            return UNSTAMPED.to_owned();
        };
        let short = commit.get(..STAMP_REV_LEN).unwrap_or(commit);
        let mut parts = Vec::new();
        if let Some(time) = known(self.stamp.time) {
            parts.push(time.to_owned());
        }
        parts.push(format!("g{short}"));
        if self.stamp.dirty {
            parts.push("dirty".to_owned());
        }
        parts.join("-")
    }

    /// The version and stamp, for a startup log line.
    pub fn short(&self) -> String {
        format!("{} ({})", self.version, self.stamp_string())
    }

    /// The first line of `--version`. The sandbox bundle tools compare
    /// its last word with a manifest, so the stamp stays last.
    fn summary(&self) -> String {
        format!("{} {}", self.name, self.short())
    }

    /// Everything `--version` prints.
    fn report(&self) -> String {
        self.report_for(std::env::consts::OS)
    }

    fn report_for(&self, os: &str) -> String {
        let mut lines = vec![self.summary()];
        let mut field = |label: &str, value: String| {
            lines.push(format!("  {label:<10} {value}"));
        };
        match self.commit() {
            Some(commit) if self.stamp.dirty => {
                field("commit", format!("{commit}, with uncommitted changes"));
            }
            Some(commit) => field("commit", commit.to_owned()),
            None => field("commit", "unknown".to_owned()),
        }
        if let Some(time) = known(self.stamp.time) {
            field("committed", time.to_owned());
        }
        if !self.migrate_protocols.is_empty() {
            field("migration", self.migrate_protocols.join(", "));
        }
        if let Some(Kernel { vmm, viona }) = kernel_for(os) {
            field(
                "kernel",
                format!(
                    "built for VMM interface {vmm}, viona interface {viona}"
                ),
            );
        }
        lines.join("\n")
    }

    /// What `--version --json` prints. A field the build did not record,
    /// or that its target does not have, is null.
    fn json(&self) -> Value {
        self.json_for(std::env::consts::OS)
    }

    fn json_for(&self, os: &str) -> Value {
        let kernel = kernel_for(os);
        json!({
            "name": self.name,
            "version": self.version,
            "stamp": self.stamp_string(),
            "commit": self.commit(),
            "dirty": self.stamp.dirty,
            "commit_time": known(self.stamp.time),
            "migrate_protocols": self.migrate_protocols,
            "kernel": {
                "vmm_interface": kernel.as_ref().map(|k| k.vmm),
                "viona_interface": kernel.as_ref().map(|k| k.viona),
            },
        })
    }

    /// Answer `--version`, as JSON when `json` is set.
    ///
    /// The text goes out in one write, and a reader that has left is
    /// not a failure: `--version | head -1` closes the pipe after the
    /// first line, and `println!` panics on that.
    pub fn print(&self, json: bool) -> ExitCode {
        let mut text = if json {
            format!("{:#}", self.json())
        } else {
            self.report()
        };
        text.push('\n');
        let mut out = std::io::stdout().lock();
        match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "fc4461de0123456789abcdef0123456789abcdef";

    fn stamped_build() -> BuildInfo {
        BuildInfo {
            name: "rshyve",
            version: "0.9.0",
            stamp: BuildStamp {
                commit: COMMIT,
                dirty: false,
                time: "20261121T143916Z",
            },
            migrate_protocols: &["vmm-migrate-ron/13", "vmm-migrate-ron/12"],
        }
    }

    fn unstamped_build() -> BuildInfo {
        BuildInfo {
            name: "rshyve",
            version: "0.9.0",
            stamp: BuildStamp {
                commit: "",
                dirty: false,
                time: "",
            },
            migrate_protocols: &[],
        }
    }

    #[test]
    fn a_stamped_build_names_its_time_and_commit() {
        let info = stamped_build();
        assert_eq!(info.summary(), "rshyve 0.9.0 (20261121T143916Z-gfc4461de)");
        assert_eq!(info.short(), "0.9.0 (20261121T143916Z-gfc4461de)");
    }

    /// The node agent and the bundle build read the stamp as the last
    /// word of the first line.
    #[test]
    fn the_stamp_is_the_last_word_of_the_first_line() {
        for info in [stamped_build(), unstamped_build()] {
            let report = info.report();
            let first = report.lines().next().unwrap_or_default();
            let last = first.split_whitespace().next_back();
            assert_eq!(
                last,
                Some(format!("({})", info.stamp_string()).as_str())
            );
        }
    }

    #[test]
    fn a_changed_tree_keeps_the_marker_and_a_clean_commit_name() {
        let mut info = stamped_build();
        info.stamp.dirty = true;
        assert_eq!(info.stamp_string(), "20261121T143916Z-gfc4461de-dirty");
        let json = info.json();
        assert_eq!(json["commit"], COMMIT);
        assert_eq!(json["dirty"], true);
        assert!(info.report().contains("with uncommitted changes"));
    }

    #[test]
    fn a_commit_alone_still_makes_a_stamp() {
        let mut info = unstamped_build();
        info.stamp.commit = "3a40bd9";
        assert_eq!(info.summary(), "rshyve 0.9.0 (g3a40bd9)");
    }

    #[test]
    fn an_unstamped_build_says_so_and_claims_nothing() {
        let info = unstamped_build();
        assert_eq!(info.summary(), "rshyve 0.9.0 (unstamped)");
        let json = info.json();
        assert_eq!(json["stamp"], "unstamped");
        assert!(json["commit"].is_null());
        assert!(json["commit_time"].is_null());
        assert_eq!(json["dirty"], false);
        assert!(info.report().contains("  commit     unknown"));
    }

    #[test]
    fn the_report_and_the_json_hold_the_same_fields() {
        let info = stamped_build();
        let report = info.report_for("illumos");
        let json = info.json_for("illumos");
        let lines: Vec<&str> = report.lines().collect();
        for (label, field) in
            [("commit", "commit"), ("committed", "commit_time")]
        {
            let value = json[field].as_str().unwrap_or_default();
            assert!(!value.is_empty(), "{field} is empty");
            let line = format!("  {label:<10} {value}");
            assert!(lines.contains(&line.as_str()), "no line {line:?}");
        }
        let first = format!(
            "{} {} ({})",
            json["name"].as_str().unwrap_or_default(),
            json["version"].as_str().unwrap_or_default(),
            json["stamp"].as_str().unwrap_or_default()
        );
        assert_eq!(lines.first(), Some(&first.as_str()));
        for protocol in info.migrate_protocols {
            assert!(report.contains(protocol));
        }
        assert_eq!(json["kernel"]["vmm_interface"], VMM_INTERFACE);
        assert_eq!(json["kernel"]["viona_interface"], VIONA_INTERFACE);
        let kernel = format!(
            "  kernel     built for VMM interface {VMM_INTERFACE}, \
             viona interface {VIONA_INTERFACE}"
        );
        assert_eq!(lines.last(), Some(&kernel.as_str()));
        assert_eq!(json["migrate_protocols"][0], "vmm-migrate-ron/13");
    }

    #[test]
    fn a_freebsd_build_names_no_illumos_kernel_interface() {
        let info = stamped_build();
        let json = info.json_for("freebsd");
        assert!(json["kernel"]["vmm_interface"].is_null());
        assert!(json["kernel"]["viona_interface"].is_null());
        let report = info.report_for("freebsd");
        assert!(!report.contains("kernel"), "{report}");
        assert!(!report.contains("viona"), "{report}");
        let illumos = info.report_for("illumos");
        assert_eq!(illumos.lines().count(), report.lines().count() + 1);
        assert!(illumos.starts_with(&report));
    }
}
