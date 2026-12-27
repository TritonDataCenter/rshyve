// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The rshyve command line for a zone.
//!
//! The devices, slots and SMBIOS strings are the ones the bhyve brand's
//! `boot.c` gives a zone, so a guest moved between the two brands sees
//! the same machine. The options only rshyve has (`hyperv`, `vtpm`,
//! `cpu-baseline`, `reservoir`) are zonecfg attrs of their own.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;

use crate::cmdfile;
use crate::firmware::Firmware;
use crate::zonecfg::ZoneCfg;

const BOOTROM_UEFI: &str = "/usr/share/bhyve/uefi-rom.bin";
const BOOTROM_CSM: &str = "/usr/share/bhyve/uefi-csm-rom.bin";

/// A vTPM's state has to outlive the VMM instance name, which follows
/// the zone's id on this host.
const VTPM_STATE_DIR: &str = "/var/db/rshyve/tpm";

// Windows wants AHCI in slots 3 to 6 and the LPC bridge in slot 31.
const SLOT_HOSTBRIDGE: u32 = 0;
// Where rshyve's chipset puts its ISA bridge, whatever the `lpc` slot is.
const SLOT_ISA: u32 = 1;
const SLOT_CD: u32 = 3;
const SLOT_BOOT_DISK: u32 = 4;
const SLOT_OTHER_DISKS: u32 = 5;
const SLOT_NICS: u32 = 6;
const SLOT_FBUF: u32 = 30;
const SLOT_LPC: u32 = 31;

/// `bus:dev:func`, or the shorter forms bhyve takes.
fn parse_pci_slot(s: &str) -> Result<(u32, u32, u32)> {
    let parts: Vec<u32> = s
        .split(':')
        .map(|p| p.parse::<u32>())
        .collect::<Result<_, _>>()
        .map_err(|_| anyhow!("illegal PCI slot: {s}"))?;
    let (bus, dev, func) = match parts[..] {
        [bus, dev, func] => (bus, dev, func),
        [dev, func] => (0, dev, func),
        [dev] => (0, dev, 0),
        _ => bail!("illegal PCI slot: {s}"),
    };
    if bus > 255 || dev > 31 || func > 7 {
        bail!("illegal PCI slot: {s}");
    }
    Ok((bus, dev, func))
}

fn push_opt(args: &mut Vec<String>, flag: &str, value: impl Into<String>) {
    args.push(flag.to_string());
    args.push(value.into());
}

fn smbios(args: &mut Vec<String>, cfg: &ZoneCfg, zone: &str, uname_v: &str) {
    if let Some(uuid) = cfg.uuid() {
        push_opt(args, "-U", uuid);
    }
    // sysinfo reports the platform stamp the same way.
    let version = uname_v.strip_prefix("joyent_").unwrap_or("?");
    push_opt(
        args,
        "-B",
        format!(
            "1,manufacturer=Joyent,product=SmartDC HVM,version=7.{version},\
             serial={zone},sku=001,family=Virtual Machine"
        ),
    );
}

fn lpc(args: &mut Vec<String>, cfg: &ZoneCfg, firmware: Option<&Firmware>) {
    push_opt(args, "-s", format!("{SLOT_LPC},lpc"));
    let bootrom = match (cfg.attr("bootrom"), firmware) {
        (Some("uefi"), Some(fw)) => format!("{},{}", fw.code, fw.vars),
        (Some("uefi"), None) => BOOTROM_UEFI.to_string(),
        (Some("bios") | None, _) => BOOTROM_CSM.to_string(),
        (Some(path), _) => path.to_string(),
    };
    push_opt(args, "-l", format!("bootrom,{bootrom}"));
    for port in ["com1", "com2"] {
        if let Some(backend) = cfg.attr(port) {
            push_opt(args, "-l", format!("{port},{backend}"));
        }
    }
}

fn hostbridge(args: &mut Vec<String>, cfg: &ZoneCfg) {
    let conf = match cfg.attr("hostbridge") {
        Some("none") => return,
        // A value with `=` is a whole configuration, not a model name.
        Some(raw) if raw.contains('=') => raw.to_string(),
        Some(model) => format!("model={model}"),
        None => "model=i440fx".to_string(),
    };
    push_opt(args, "-s", format!("{SLOT_HOSTBRIDGE},hostbridge,{conf}"));
}

#[derive(Default)]
struct DiskSlots {
    boot: Option<String>,
    next_cd: u32,
    next_other: u32,
}

fn disk(
    cfg: &ZoneCfg,
    dev: &str,
    path: &str,
    model: &str,
    slots: &mut DiskSlots,
) -> Result<String> {
    let is_boot = cfg.device(dev, "boot") == Some("true");
    if is_boot {
        if let Some(first) = &slots.boot {
            bail!("multiple boot disks: {first} {path}");
        }
        slots.boot = Some(path.to_string());
    }
    let is_cdrom = cfg.device(dev, "media") == Some("cdrom");
    let (bus, slot, func) = match cfg.device(dev, "pci-slot") {
        Some(s) => parse_pci_slot(s).with_context(|| format!("disk {path}"))?,
        None if is_boot => (0, SLOT_BOOT_DISK, 0),
        None if is_cdrom => {
            slots.next_cd += 1;
            (0, SLOT_CD, slots.next_cd - 1)
        }
        None => {
            slots.next_other += 1;
            (0, SLOT_OTHER_DISKS, slots.next_other - 1)
        }
    };
    if func > 7 {
        bail!("disk {path}: PCI slot {slot} is full, set a pci-slot");
    }
    if bus == 0 && func == 0 && (slot == SLOT_HOSTBRIDGE || slot == SLOT_ISA) {
        bail!("disk {path}: PCI slot 0:{slot}:0 is part of the chipset");
    }
    let mut spec = match (model, is_cdrom) {
        ("virtio", _) => format!("{bus}:{slot}:{func},virtio-blk,{path}"),
        ("nvme", _) => format!("{bus}:{slot}:{func},nvme,{path}"),
        ("ahci", true) => format!("{bus}:{slot}:{func},ahci-cd,{path}"),
        ("ahci", false) => bail!(
            "disk {path}: rshyve has no AHCI disk, use model virtio or nvme"
        ),
        _ => bail!("disk {path}: unknown disk model '{model}'"),
    };
    if model == "virtio" {
        // The operator-facing name is "trim"; bhyve calls it "delete".
        if cfg.device(dev, "notrim") == Some("true") {
            spec.push_str(",nodelete");
        }
        // 0 means whatever the volume advertises.
        match cfg.device(dev, "guest-block-size") {
            None | Some("0") => {}
            // A size, or logical/physical sizes. rshyve takes only a
            // logical size, and uses 512 for anything it cannot parse.
            Some(size) => {
                let (logical, physical) =
                    size.split_once('/').unwrap_or((size, size));
                let valid = match (logical.parse(), physical.parse()) {
                    (Ok(l), Ok(p)) => {
                        let (l, p): (u32, u32) = (l, p);
                        (512..=65536).contains(&l)
                            && l.is_power_of_two()
                            && p.is_power_of_two()
                            && p >= l
                    }
                    _ => false,
                };
                if !valid {
                    bail!("disk {path}: bad guest_block_size '{size}'");
                }
                spec.push_str(&format!(",sectorsize={logical}"));
            }
        }
    }
    Ok(spec)
}

fn devices(args: &mut Vec<String>, cfg: &ZoneCfg) -> Result<()> {
    let mut slots = DiskSlots::default();
    for dev in cfg.devices() {
        let path = cfg
            .device(dev, "path")
            .ok_or_else(|| anyhow!("device {dev} has no path"))?;
        // A comma would start a new option of the device.
        if path.contains(',') {
            bail!("device path '{path}' contains a comma");
        }
        let model = cfg
            .device(dev, "model")
            .ok_or_else(|| anyhow!("device {path} has no model"))?;
        let spec = if model == "passthru" {
            let slot = cfg
                .device(dev, "pci-slot")
                .ok_or_else(|| anyhow!("device {path} has no PCI slot"))?;
            let (bus, slot, func) = parse_pci_slot(slot)
                .with_context(|| format!("device {path}"))?;
            format!("{bus}:{slot}:{func},passthru,{path}")
        } else {
            disk(cfg, dev, path, model, &mut slots)?
        };
        push_opt(args, "-s", spec);
    }
    Ok(())
}

fn nets(args: &mut Vec<String>, cfg: &ZoneCfg) -> Result<()> {
    let nets = cfg.nets();
    let mut primary: Option<&str> = None;
    // Function 0 is the primary's.
    let mut next_func = 1;
    for net in &nets {
        let func = if cfg.net(net, "primary") == Some("true") {
            if let Some(first) = primary {
                bail!("multiple primary nets: {first} {net}");
            }
            primary = Some(net);
            0
        } else {
            next_func += 1;
            next_func - 1
        };
        if func > 7 {
            bail!("too many nets: {net} does not fit in PCI slot {SLOT_NICS}");
        }
        // A VNIC that may spoof MACs has to see frames for them.
        let promisc = if cfg.net(net, "allow-mac-spoofing") == Some("true") {
            ",promiscphys=true"
        } else {
            ""
        };
        push_opt(
            args,
            "-s",
            format!("{SLOT_NICS}:{func},virtio-net-viona,{net}{promisc}"),
        );
    }
    if !nets.is_empty() && primary.is_none() {
        bail!("no primary net has been specified");
    }
    Ok(())
}

fn rshyve_options(args: &mut Vec<String>, cfg: &ZoneCfg) {
    if cfg.attr_is_true("reservoir") {
        args.push("-S".to_string());
    }
    if cfg.attr_is_true("hyperv") {
        args.push("--hyperv".to_string());
    }
    if cfg.attr_is_true("vtpm") {
        args.push("--vtpm".to_string());
        push_opt(args, "--vtpm-state-dir", VTPM_STATE_DIR);
    }
    if let Some(level) = cfg.attr("cpu-baseline") {
        push_opt(args, "--cpu-baseline", level);
    }
}

fn extra_opts(args: &mut Vec<String>, cfg: &ZoneCfg) {
    if let Some(opts) = cfg.attr("bhyve-extra-opts") {
        args.extend(
            opts.split([' ', '\t'])
                .filter(|t| !t.is_empty())
                .map(str::to_string),
        );
    }
}

fn vnc_is_on(cfg: &ZoneCfg) -> bool {
    cfg.attr("vnc-port") != Some("-1")
}

/// The VNC password, which the boot hook leaves in
/// [`cmdfile::VNC_PASSWORD`].
pub fn vnc_password(cfg: &ZoneCfg) -> Result<Option<String>> {
    let Some(b64) = cfg.attr("vnc-password").filter(|_| vnc_is_on(cfg)) else {
        return Ok(None);
    };
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| anyhow!("vnc_password is not valid base64"))?;
    let password = String::from_utf8(raw)
        .map_err(|_| anyhow!("vnc_password is not valid UTF-8"))?;
    // rshyve drops a trailing newline, which could leave no password.
    if password.is_empty() || password.contains(char::is_control) {
        bail!("vnc_password is empty or has a control character");
    }
    Ok(Some(password))
}

/// The frame buffer, and an xHCI tablet so the pointer tracks.
fn fbuf(args: &mut Vec<String>, cfg: &ZoneCfg) {
    if !vnc_is_on(cfg) {
        return;
    }
    let mut spec = format!("{SLOT_FBUF}:0,fbuf,vga=off,unix=/tmp/vm.vnc");
    if cfg.attr("vnc-password").is_some() {
        spec.push_str(&format!(",password-file=/{}", cmdfile::VNC_PASSWORD));
    }
    push_opt(args, "-s", spec);
    push_opt(args, "-s", format!("{SLOT_FBUF}:1,xhci,tablet"));
}

/// Build the argument vector, `argv[0]` included.
///
/// `uname_v` is the platform's `uname -v`. `firmware` is rshyve's own
/// firmware, for a zone that boots UEFI on an image that has it.
pub fn build(
    cfg: &ZoneCfg,
    zone: &str,
    uname_v: &str,
    firmware: Option<&Firmware>,
) -> Result<Vec<String>> {
    // -H: leave the vCPU loop on HLT.
    let mut args = vec!["rshyve".to_string(), "-H".to_string()];
    smbios(&mut args, cfg, zone, uname_v);
    lpc(&mut args, cfg, firmware);
    hostbridge(&mut args, cfg);
    if let Some(vcpus) = cfg.attr("vcpus") {
        push_opt(&mut args, "-c", vcpus);
    }
    if let Some(ram) = cfg.attr("ram") {
        push_opt(&mut args, "-m", ram);
    }
    devices(&mut args, cfg)?;
    nets(&mut args, cfg)?;
    rshyve_options(&mut args, cfg);
    extra_opts(&mut args, cfg);
    fbuf(&mut args, cfg);
    // The VM name is positional and comes last.
    args.push(match cfg.did() {
        Some(did) => format!("SYSbhyve-{did}"),
        None => "SYSbhyve-unknown".to_string(),
    });
    if let Some(bad) = args.iter().find(|a| a.contains('\0')) {
        bail!("argument contains a NUL: {bad:?}");
    }
    Ok(args)
}

/// Run the arguments through the parser of the rshyve this brand was
/// built with, so a setting it would refuse fails the boot hook with a
/// message instead of ending the zone a moment after it starts.
///
/// Only for the platform's rshyve. One that `rshyve-path` names may be
/// newer and take arguments this parser does not know.
pub fn check(args: &[String]) -> Result<vmm_config::Cli> {
    let cli = vmm_config::Cli::try_parse_named("rshyve", args)
        .map_err(|e| anyhow!("rshyve refuses this configuration: {e}"))?;
    cli.max_cpus().context("vcpus")?;
    cli.mem_size().context("ram")?;
    Ok(cli)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISK0: &str = "_dev_zvol_rdsk_zones_u_disk0";
    const DISK1: &str = "_dev_zvol_rdsk_zones_u_disk1";

    fn base() -> Vec<(String, String)> {
        [
            ("uuid", "6488e971-2bd4-46b4-8868-224b19379b45"),
            ("did", "36"),
            ("attr_ram", "2048"),
            ("attr_vcpus", "2"),
            ("attr_bootrom", "uefi"),
            ("attr_com1", "/dev/zconsole"),
            ("attr_com2", "socket,/tmp/vm.ttyb"),
            ("device_resources", "_dev_zvol_rdsk_zones_u_disk0 "),
            (
                "device__dev_zvol_rdsk_zones_u_disk0_path",
                "/dev/zvol/rdsk/zones/u/disk0",
            ),
            ("device__dev_zvol_rdsk_zones_u_disk0_model", "virtio"),
            ("device__dev_zvol_rdsk_zones_u_disk0_boot", "true"),
        ]
        .into_iter()
        .map(|(k, v)| (format!("_ZONECFG_{k}"), v.to_string()))
        .collect()
    }

    fn cfg_with(extra: &[(&str, &str)]) -> ZoneCfg {
        let mut vars = base();
        for (k, v) in extra {
            let key = format!("_ZONECFG_{k}");
            vars.retain(|(existing, _)| *existing != key);
            vars.push((key, v.to_string()));
        }
        ZoneCfg::from_vars(vars)
    }

    fn build_with(extra: &[(&str, &str)]) -> Result<Vec<String>> {
        let args =
            build(&cfg_with(extra), "zone-a", "joyent_20261119T153138Z", None)?;
        check(&args)?;
        Ok(args)
    }

    #[test]
    fn building_alone_leaves_unknown_arguments_to_the_program() {
        let cfg = cfg_with(&[("attr_bhyve_extra_opts", "--a-newer-flag")]);
        let args = build(&cfg, "zone-a", "joyent_1", None).unwrap();
        assert!(args.iter().any(|a| a == "--a-newer-flag"));
        assert!(check(&args).is_err());
    }

    #[test]
    fn a_plain_zone_gets_the_bhyve_brand_machine() {
        let args = build_with(&[]).unwrap();
        assert_eq!(
            args,
            [
                "rshyve",
                "-H",
                "-U",
                "6488e971-2bd4-46b4-8868-224b19379b45",
                "-B",
                "1,manufacturer=Joyent,product=SmartDC HVM,\
                 version=7.20261119T153138Z,serial=zone-a,sku=001,\
                 family=Virtual Machine",
                "-s",
                "31,lpc",
                "-l",
                "bootrom,/usr/share/bhyve/uefi-rom.bin",
                "-l",
                "com1,/dev/zconsole",
                "-l",
                "com2,socket,/tmp/vm.ttyb",
                "-s",
                "0,hostbridge,model=i440fx",
                "-c",
                "2",
                "-m",
                "2048",
                "-s",
                "0:4:0,virtio-blk,/dev/zvol/rdsk/zones/u/disk0",
                "-s",
                "30:0,fbuf,vga=off,unix=/tmp/vm.vnc",
                "-s",
                "30:1,xhci,tablet",
                "SYSbhyve-36",
            ]
        );
    }

    #[test]
    fn rshyve_only_attrs_become_flags_before_the_vm_name() {
        let args = build_with(&[
            ("attr_hyperv", "true"),
            ("attr_vtpm", "true"),
            ("attr_cpu_baseline", "avx2"),
            ("attr_reservoir", "true"),
        ])
        .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains(
            " -S --hyperv --vtpm --vtpm-state-dir /var/db/rshyve/tpm \
             --cpu-baseline avx2 "
        ));
        assert_eq!(args.last().unwrap(), "SYSbhyve-36");
    }

    #[test]
    fn rshyve_reads_the_arguments_the_way_the_brand_means_them() {
        let args = build_with(&[
            ("attr_hyperv", "true"),
            ("attr_vtpm", "true"),
            ("attr_cpu_baseline", "avx2"),
            ("attr_reservoir", "true"),
            ("attr_bhyve_extra_opts", "-o migrate.export=true"),
        ])
        .unwrap();
        let cli = check(&args).unwrap();
        assert_eq!(cli.vm_name, "SYSbhyve-36");
        assert!(cli.hyperv && cli.vtpm && cli.use_reservoir());
        assert_eq!(cli.cpu_baseline, "avx2");
        assert_eq!(
            cli.vtpm_state_dir.as_deref(),
            Some(std::path::Path::new(VTPM_STATE_DIR))
        );
        assert_eq!(cli.config_opt("migrate.export"), Some("true"));
        assert_eq!(cli.num_cpus().unwrap(), 2);
        assert_eq!(cli.pci_slot.len(), 5);
    }

    #[test]
    fn a_setting_rshyve_would_refuse_fails_the_build() {
        for bad in [
            ("attr_bhyve_extra_opts", "--no-such-flag"),
            ("attr_vcpus", "many"),
            ("attr_ram", "lots"),
        ] {
            assert!(build_with(&[bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_false_attr_adds_nothing() {
        let args = build_with(&[("attr_hyperv", "false")]).unwrap();
        assert!(!args.iter().any(|a| a == "--hyperv"));
    }

    #[test]
    fn extra_opts_split_on_blanks() {
        let args = build_with(&[(
            "attr_bhyve_extra_opts",
            "-o  migrate.export=true\t--priv-drop=true",
        )])
        .unwrap();
        let at = args.iter().position(|a| a == "-o").unwrap();
        assert_eq!(
            &args[at..at + 3],
            ["-o", "migrate.export=true", "--priv-drop=true"]
        );
    }

    #[test]
    fn disks_take_their_slot_from_the_config_or_by_role() {
        let args = build_with(&[
            ("device_resources", &format!("{DISK0} {DISK1}")),
            (
                &format!("device_{DISK1}_path"),
                "/dev/zvol/rdsk/zones/u/disk1",
            ),
            (&format!("device_{DISK1}_model"), "nvme"),
        ])
        .unwrap();
        assert!(args
            .iter()
            .any(|a| a == "0:5:0,nvme,/dev/zvol/rdsk/zones/u/disk1"));

        let args = build_with(&[
            (&format!("device_{DISK0}_pci_slot"), "0:4:1"),
            (&format!("device_{DISK0}_notrim"), "true"),
            (&format!("device_{DISK0}_guest_block_size"), "4096"),
        ])
        .unwrap();
        assert!(args.iter().any(|a| a
            == "0:4:1,virtio-blk,/dev/zvol/rdsk/zones/u/disk0,nodelete,\
                sectorsize=4096"));
    }

    #[test]
    fn a_guest_block_size_reaches_rshyve_as_its_logical_size() {
        let size = format!("device_{DISK0}_guest_block_size");
        for (asked, want) in
            [("512/4096", 512), ("4096/4096", 4096), ("512/131072", 512)]
        {
            let args = build_with(&[(&size, asked)]).unwrap();
            let sent = format!(",sectorsize={want}");
            assert!(args.iter().any(|a| a.ends_with(&sent)), "{asked}");
        }
        let args = build_with(&[(&size, "0")]).unwrap();
        assert!(!args.iter().any(|a| a.contains("sectorsize")));
        for bad in [
            "4k",
            "512/",
            "512/4096/8192",
            "512,ro",
            "256",
            "777",
            "4096/512",
        ] {
            assert!(build_with(&[(&size, bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_ahci_disk_is_refused_and_an_ahci_cdrom_is_not() {
        let err = build_with(&[(&format!("device_{DISK0}_model"), "ahci")])
            .unwrap_err();
        assert!(err.to_string().contains("no AHCI disk"), "{err}");

        let args = build_with(&[
            (&format!("device_{DISK0}_model"), "ahci"),
            (&format!("device_{DISK0}_media"), "cdrom"),
            (&format!("device_{DISK0}_boot"), "false"),
        ])
        .unwrap();
        assert!(args
            .iter()
            .any(|a| a == "0:3:0,ahci-cd,/dev/zvol/rdsk/zones/u/disk0"));
    }

    #[test]
    fn a_device_path_cannot_add_options() {
        let err = build_with(&[(
            &format!("device_{DISK0}_path"),
            "/dev/zvol/rdsk/x,ro",
        )])
        .unwrap_err();
        assert!(err.to_string().contains("comma"), "{err}");
    }

    #[test]
    fn nets_need_one_primary_which_gets_function_zero() {
        let two = [
            ("net_resources", "net0 net1"),
            ("net_net1_primary", "true"),
            ("net_net0_allow_mac_spoofing", "true"),
        ];
        let args = build_with(&two).unwrap();
        assert!(args
            .iter()
            .any(|a| a == "6:1,virtio-net-viona,net0,promiscphys=true"));
        assert!(args.iter().any(|a| a == "6:0,virtio-net-viona,net1"));

        let err = build_with(&[("net_resources", "net0")]).unwrap_err();
        assert!(err.to_string().contains("no primary net"), "{err}");

        let err = build_with(&[
            ("net_resources", "net0 net1"),
            ("net_net0_primary", "true"),
            ("net_net1_primary", "true"),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("multiple primary"), "{err}");
    }

    #[test]
    fn vnc_can_be_off_and_its_password_stays_out_of_the_arguments() {
        let args = build_with(&[("attr_vnc_port", "-1")]).unwrap();
        assert!(!args.iter().any(|a| a.contains("fbuf")));

        // "a,w=1"
        let vars = [("attr_vnc_password", "YSx3PTE=")];
        let args = build_with(&vars).unwrap();
        assert!(args.iter().any(|a| a
            == "30:0,fbuf,vga=off,unix=/tmp/vm.vnc,\
                password-file=/var/run/rshyve/vnc-password"));
        assert_eq!(
            vnc_password(&cfg_with(&vars)).unwrap().as_deref(),
            Some("a,w=1")
        );
        assert_eq!(vnc_password(&cfg_with(&[])).unwrap(), None);
        let off = [("attr_vnc_port", "-1"), ("attr_vnc_password", "bad!")];
        assert_eq!(vnc_password(&cfg_with(&off)).unwrap(), None);
        // Not base64, "\n" and "a\0".
        for bad in ["not base64!", "Cg==", "YQA="] {
            let cfg = cfg_with(&[("attr_vnc_password", bad)]);
            assert!(vnc_password(&cfg).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_disk_must_fit_beside_the_chipset_and_in_its_slot() {
        let slot = format!("device_{DISK0}_pci_slot");
        for taken in ["0:0:0", "0:1:0", "1"] {
            assert!(build_with(&[(&slot, taken)]).is_err(), "{taken}");
        }
        assert!(build_with(&[(&slot, "0:1:1")]).is_ok());

        let mut vars = vec![("device_resources".into(), String::new())];
        for i in 0..9 {
            vars[0].1.push_str(&format!("d{i} "));
            vars.push((format!("device_d{i}_path"), format!("/dev/d{i}")));
            vars.push((format!("device_d{i}_model"), "virtio".into()));
        }
        let build_disks = |vars: &[(String, String)]| {
            let vars: Vec<(&str, &str)> =
                vars.iter().map(|(k, v)| (&k[..], &v[..])).collect();
            build_with(&vars)
        };
        assert!(build_disks(&vars).is_err());
        vars[0].1.truncate("d0 d1 d2 d3 d4 d5 d6 d7 ".len());
        assert!(build_disks(&vars).is_ok());
    }

    #[test]
    fn more_vcpus_than_maxcpus_is_refused() {
        let vars = [("attr_vcpus", "cpus=4,maxcpus=2")];
        assert!(build_with(&vars).is_err());
    }

    #[test]
    fn pci_slots_parse_like_bhyve() {
        assert_eq!(parse_pci_slot("0:4:1").unwrap(), (0, 4, 1));
        assert_eq!(parse_pci_slot("4:1").unwrap(), (0, 4, 1));
        assert_eq!(parse_pci_slot("7").unwrap(), (0, 7, 0));
        for bad in ["", "0:32:0", "0:4:8", "256:1:0", "a:b", "1:2:3:4"] {
            assert!(parse_pci_slot(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rshyve_firmware_is_for_uefi_zones_only() {
        let fw = Firmware {
            code: "/usr/share/rshyve/uefi-code.fd".to_string(),
            vars: "/var/db/rshyve/uefi-vars.fd".to_string(),
        };
        let bootrom = |extra: &[(&str, &str)]| {
            let args =
                build(&cfg_with(extra), "z", "joyent_1", Some(&fw)).unwrap();
            let cli = check(&args).unwrap();
            cli.lpc
                .into_iter()
                .find(|l| l.starts_with("bootrom,"))
                .unwrap()
        };
        assert_eq!(
            bootrom(&[]),
            "bootrom,/usr/share/rshyve/uefi-code.fd,\
             /var/db/rshyve/uefi-vars.fd"
        );
        assert_eq!(
            bootrom(&[("attr_bootrom", "bios")]),
            "bootrom,/usr/share/bhyve/uefi-csm-rom.bin"
        );
        assert_eq!(
            bootrom(&[("attr_bootrom", "/fw/code.fd,/fw/vars.fd")]),
            "bootrom,/fw/code.fd,/fw/vars.fd"
        );
    }

    #[test]
    fn the_bootrom_defaults_to_the_csm_image() {
        let mut vars = base();
        vars.retain(|(k, _)| k != "_ZONECFG_attr_bootrom");
        let args =
            build(&ZoneCfg::from_vars(vars), "z", "other", None).unwrap();
        assert!(args
            .iter()
            .any(|a| a == "bootrom,/usr/share/bhyve/uefi-csm-rom.bin"));
        assert!(args.iter().any(|a| a.contains("version=7.?,")));
    }
}
