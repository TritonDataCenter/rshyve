// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `--display`: a desktop the guest draws with its own virtio-gpu and
//! virtio-input drivers, served over RDP from this process.
//!
//! The flag adds three functions in one slot: the GPU, a keyboard and
//! a tablet. The RDP listener is a Unix socket only. The node reaches
//! it through its authenticated tunnel, and RDP still asks for TLS and
//! the one account the flag names.

mod attach;
mod control;

use vmm_config::Cli;
use vmm_core::listen::Listen;
use vmm_machine::devspec;
use vmm_machine::rdpspec::{RdpKeys, RdpSpec};

pub(crate) use attach::Attached;
pub(crate) use control::{Desktop, NO_DESKTOP};

/// The PCI slot the desktop takes. Below the brand's display slot (30)
/// and its LPC (31), and above the disks and NICs tritond-vmadm places.
pub(crate) const DISPLAY_SLOT: u8 = 29;

/// The GPU and input devices carry no snapshot state, so a desktop VM
/// is never saved or restored with its memory.
pub(crate) const NO_SNAPSHOT: &str =
    "a VM with --display has no memory snapshot; its GPU and input \
     devices carry no saved state";

/// The smallest and largest desktop the flag offers. The guest may
/// pick another mode later; the device's budget bounds that.
const MIN_SIZE: (u32, u32) = (640, 480);
const MAX_SIZE: (u32, u32) = (3840, 2160);

/// The drivers `--display` attaches, which a `-s` spec may not name.
const DRIVERS: [&str; 2] = ["virtio-gpu", "virtio-input"];

const FLAG: &str = "--display";

/// What `--display` asked for.
#[derive(Debug)]
pub(crate) struct DisplayPlan {
    width: u32,
    height: u32,
    rdp: Option<RdpSpec>,
}

impl DisplayPlan {
    /// The plan `--display` asks for, or `None` without the flag.
    /// The RDP password file is read here, before the privilege lock.
    pub(crate) fn from_cli(cli: &Cli) -> anyhow::Result<Option<Self>> {
        refuse_display_specs(&cli.pci_slot)?;
        let Some(text) = cli.display.as_deref() else {
            return Ok(None);
        };
        let plan = parse(text)?;
        refuse_slot_in_use(&cli.pci_slot)?;
        Ok(Some(plan))
    }

    /// The three device specs, in the grammar the attach pass reads.
    pub(crate) fn specs(&self) -> [String; 3] {
        [
            format!("{DISPLAY_SLOT}:0,virtio-gpu"),
            format!("{DISPLAY_SLOT}:1,virtio-input,keyboard"),
            format!("{DISPLAY_SLOT}:2,virtio-input,tablet"),
        ]
    }

    /// The registry ids those specs produce, for the lock's witness.
    pub(crate) fn witness_ids(&self) -> Vec<String> {
        self.specs().iter().map(|s| devspec::device_id(s)).collect()
    }
}

/// Parse `WxH[,rdp-key=value...]`.
fn parse(text: &str) -> anyhow::Result<DisplayPlan> {
    let mut fields = text.split(',');
    let size = fields.next().unwrap_or("");
    let (width, height) = parse_size(size)?;
    let mut keys = RdpKeys::default();
    for opt in fields {
        if !keys.take(FLAG, opt)? {
            anyhow::bail!("{FLAG}: '{opt}' is not a {FLAG} option");
        }
    }
    let rdp = keys.finish(FLAG)?;
    if let Some(spec) = &rdp {
        anyhow::ensure!(
            matches!(spec.addr, Listen::Unix(_)),
            "{FLAG}: RDP listens on a Unix socket only; use rdp=unix:/path"
        );
        anyhow::ensure!(
            cfg!(feature = "rdp"),
            "{FLAG}: RDP was asked for, and this firehyve was built \
             without its `rdp` feature"
        );
    }
    Ok(DisplayPlan { width, height, rdp })
}

fn parse_size(size: &str) -> anyhow::Result<(u32, u32)> {
    let bad = || {
        anyhow::anyhow!(
            "{FLAG}: '{size}' is not WxH from {}x{} to {}x{}",
            MIN_SIZE.0,
            MIN_SIZE.1,
            MAX_SIZE.0,
            MAX_SIZE.1
        )
    };
    let (w, h) = size.split_once('x').ok_or_else(bad)?;
    let w: u32 = w.parse().map_err(|_| bad())?;
    let h: u32 = h.parse().map_err(|_| bad())?;
    if !(MIN_SIZE.0..=MAX_SIZE.0).contains(&w)
        || !(MIN_SIZE.1..=MAX_SIZE.1).contains(&h)
    {
        return Err(bad());
    }
    Ok((w, h))
}

/// A `-s` spec cannot add a display device: `--display` owns them, and
/// with them the RDP rules.
fn refuse_display_specs(specs: &[String]) -> anyhow::Result<()> {
    if let Some(spec) = specs
        .iter()
        .find(|s| DRIVERS.contains(&devspec::parts(s).driver))
    {
        anyhow::bail!(
            "'-s {spec}' is refused; firehyve adds virtio-gpu and \
             virtio-input through {FLAG} WxH"
        );
    }
    Ok(())
}

fn refuse_slot_in_use(specs: &[String]) -> anyhow::Result<()> {
    if let Some(spec) = specs.iter().find(|s| {
        devspec::split(s).is_ok_and(|(bdf, _, _)| bdf.dev() == DISPLAY_SLOT)
    }) {
        anyhow::bail!(
            "{FLAG} takes PCI slot {DISPLAY_SLOT}, and '-s {spec}' is in it"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use clap::FromArgMatches;

    /// A secret file as the brand writes one: mode 0600.
    fn write_private(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).expect("write password");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 0600");
    }

    fn cli(args: &[&str]) -> Cli {
        let mut argv = vec!["firehyve", "--kernel", "/vmlinux"];
        argv.extend_from_slice(args);
        argv.push("guest");
        let matches = Cli::command_named("firehyve")
            .try_get_matches_from(argv)
            .expect("argv parses");
        Cli::from_arg_matches(&matches).expect("from_arg_matches")
    }

    fn plan(args: &[&str]) -> anyhow::Result<Option<DisplayPlan>> {
        DisplayPlan::from_cli(&cli(args))
    }

    fn password_file(dir: &tempfile::TempDir) -> String {
        let pw = dir.path().join("rdp.pw");
        write_private(&pw, "s3cret\n");
        pw.display().to_string()
    }

    #[test]
    fn no_flag_adds_no_device() {
        assert!(plan(&[]).expect("plain").is_none());
    }

    #[test]
    fn a_size_alone_is_a_desktop_without_rdp() {
        let p = plan(&["--display", "1280x800"]).expect("ok").expect("plan");
        assert_eq!((p.width, p.height), (1280, 800));
        assert!(p.rdp.is_none());
        assert_eq!(
            p.specs(),
            [
                "29:0,virtio-gpu",
                "29:1,virtio-input,keyboard",
                "29:2,virtio-input,tablet"
            ]
        );
        assert_eq!(
            p.witness_ids(),
            ["virtio-gpu@29:0", "virtio-input@29:1", "virtio-input@29:2"]
        );
    }

    #[test]
    fn a_size_out_of_range_or_malformed_is_refused() {
        for size in [
            "",
            "1280",
            "1280x",
            "x800",
            "0x0",
            "639x480",
            "3841x2160",
            "1280x800x2",
            "-1x800",
            "1280X800",
            "99999999999x1",
        ] {
            assert!(
                plan(&[&format!("--display={size}")]).is_err(),
                "{size:?} was accepted"
            );
        }
    }

    #[cfg(feature = "rdp")]
    #[test]
    fn rdp_is_served_on_a_unix_socket_with_tls_and_a_password() {
        let dir = tempfile::tempdir().expect("dir");
        let pw = password_file(&dir);
        let flag = format!(
            "1280x800,rdp=unix:/rdp.sock,rdp-cert=/c.pem,rdp-key=/k.pem,\
             rdp-user=sandbox,rdp-password-file={pw}"
        );
        let p = plan(&["--display", &flag]).expect("ok").expect("plan");
        let rdp = p.rdp.expect("rdp");
        assert_eq!(rdp.addr, Listen::Unix("/rdp.sock".into()));
        assert_eq!(rdp.password, "s3cret");
    }

    #[cfg(not(feature = "rdp"))]
    #[test]
    fn a_build_without_rdp_refuses_an_rdp_plan() {
        let dir = tempfile::tempdir().expect("dir");
        let pw = password_file(&dir);
        let flag = format!(
            "1280x800,rdp=unix:/rdp.sock,rdp-cert=/c.pem,rdp-key=/k.pem,\
             rdp-user=sandbox,rdp-password-file={pw}"
        );
        let err = plan(&["--display", &flag]).expect_err("no rdp feature");
        assert!(format!("{err:#}").contains("`rdp` feature"), "{err:#}");
    }

    #[test]
    fn rdp_on_tcp_is_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let pw = password_file(&dir);
        let flag = format!(
            "1280x800,rdp=127.0.0.1:3389,rdp-cert=/c.pem,rdp-key=/k.pem,\
             rdp-user=sandbox,rdp-password-file={pw}"
        );
        let err = plan(&["--display", &flag]).expect_err("tcp");
        assert!(format!("{err:#}").contains("Unix socket"), "{err:#}");
    }

    #[test]
    fn rdp_without_tls_or_a_password_is_refused() {
        let err = plan(&["--display", "1280x800,rdp=unix:/rdp.sock"])
            .expect_err("partial");
        assert!(format!("{err:#}").contains("rdp-cert"), "{err:#}");
        assert!(plan(&["--display", "1280x800,vnc=unix:/v"]).is_err());
    }

    #[test]
    fn a_spec_cannot_add_a_display_device_or_take_its_slot() {
        let err = plan(&["-s", "5,virtio-gpu"]).expect_err("spec");
        assert!(err.to_string().contains("--display"), "{err}");
        assert!(plan(&["-s", "6, virtio-input ,tablet"]).is_err());
        let err = plan(&["--display", "1280x800", "-s", "29:3,virtio-rnd"])
            .expect_err("slot in use");
        assert!(err.to_string().contains("29"), "{err}");
        // The brand's own display slot stays ignored, not refused.
        plan(&["--display", "1280x800", "-s", "30:0,fbuf,vga=off"])
            .expect("fbuf is the brand's");
    }
}
