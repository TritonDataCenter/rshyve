// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The `-s slot,driver[,config]` grammar and each driver's config.
//!
//! One home for the text an operator types, so a device crate carries
//! no command-line syntax and both binaries parse a spec the same way.
//! A device takes typed options. The text stops here.

use std::path::PathBuf;

use vmm_devices::blkdev::DiskOptions;
use vmm_devices::pci::Bdf;
use vmm_virtio::block::VirtioBlockOpts;
use vmm_virtio::fs::{
    VirtioFsOpts, FS_QUEUE_SIZE_MAX, FS_QUEUE_SIZE_MIN, FS_TAG_LEN,
};
use vmm_virtio::vsock::packet::CID_GUEST_MIN;

use crate::parse::parse_bdf;

/// The three text fields of a spec, before any of them is checked.
///
/// Lenient on purpose: the registry ids a spec by its slot even when
/// the driver field is missing, so the split must not refuse one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecParts<'a> {
    pub slot: &'a str,
    /// Empty when the spec has no driver field.
    pub driver: &'a str,
    /// Everything after the second comma, or empty.
    pub config: &'a str,
}

/// Split a spec into its fields.
pub fn parts(spec: &str) -> SpecParts<'_> {
    let mut fields = spec.splitn(3, ',');
    SpecParts {
        slot: fields.next().unwrap_or("").trim(),
        driver: fields.next().map(str::trim).unwrap_or(""),
        config: fields.next().unwrap_or(""),
    }
}

/// Stable, operator-facing id for a spec: `driver@slot`, or the slot
/// alone when the spec names no driver.
///
/// The slot makes it unique: the PCI bus refuses a second device at one
/// BDF, so no two specs share a slot. One rule for the boot-time attach
/// pass and for hot-add, so a device has one id however it arrived.
pub fn device_id(spec: &str) -> String {
    let SpecParts { slot, driver, .. } = parts(spec);
    if driver.is_empty() {
        slot.to_string()
    } else {
        format!("{driver}@{slot}")
    }
}

/// Split a spec and resolve its address. Refuses a spec with no driver
/// field or an address that is not a BDF.
pub fn split(spec: &str) -> anyhow::Result<(Bdf, &str, &str)> {
    let SpecParts {
        slot,
        driver,
        config,
    } = parts(spec);
    anyhow::ensure!(
        !driver.is_empty(),
        "invalid PCI slot spec '{spec}': need slot,driver[,config]"
    );
    let bdf = parse_bdf(slot).ok_or_else(|| {
        anyhow::anyhow!("invalid BDF '{slot}' in spec '{spec}'")
    })?;
    Ok((bdf, driver, config))
}

fn disk_option(opts: &mut DiskOptions, opt: &str) -> bool {
    match opt {
        "ro" => opts.read_only = true,
        "nodelete" => opts.nodelete = true,
        _ => return false,
    }
    true
}

/// Parse a virtio-blk config:
/// `path[,nodelete][,ro][,sectorsize=L[/P]][,num-queues=N][,ser=S|,serial=S]`.
///
/// Unknown options are ignored so an older binary still boots a config
/// written for a newer one. A `sectorsize` this cannot give the guest is
/// refused, as C bhyve refuses it: the guest would find its partition
/// table on a disk with other sectors than the ones it was written for.
/// A path cannot contain a comma, so the split is unambiguous.
pub fn parse_blk_config(
    config: &str,
) -> anyhow::Result<(&str, VirtioBlockOpts)> {
    let mut opts = VirtioBlockOpts::default();
    let mut path = config;
    // C bhyve's virtio-blk reads `serial=` before `ser=`.
    let mut ser = None;

    if let Some(comma) = config.find(',') {
        path = &config[..comma];
        for opt in config[comma + 1..].split(',') {
            if disk_option(&mut opts.disk, opt) {
                continue;
            }
            match opt {
                s if s.starts_with("sectorsize=") => {
                    (opts.sector_size, opts.physical_size) =
                        parse_sector_size(&s["sectorsize=".len()..])?;
                }
                s if s.starts_with("num-queues=") => {
                    if let Ok(n) = s["num-queues=".len()..].parse::<u16>() {
                        if (1..=8).contains(&n) {
                            opts.num_queues = Some(n);
                        }
                    }
                }
                s if s.starts_with("serial=") => {
                    opts.serial = Some(s["serial=".len()..].to_string());
                }
                s if s.starts_with("ser=") => {
                    ser = Some(s["ser=".len()..].to_string());
                }
                _ => {}
            }
        }
    }
    opts.serial = opts.serial.or(ser);

    Ok((path, opts))
}

/// Whether a `-s` spec gives its disk a physical sector size.
pub fn has_physical_sector_size(spec: &str) -> bool {
    spec.split(',')
        .filter_map(|field| field.strip_prefix("sectorsize="))
        .any(|value| value.contains('/'))
}

/// `<logical>[/<physical>]`, C bhyve's `sectorsize=` value.
///
/// As there, only the logical size bounds the physical one: a zvol can
/// have 128 KiB blocks, and vmadm passes any power of two. And 0 is no
/// size, which leaves the default.
fn parse_sector_size(value: &str) -> anyhow::Result<(u32, Option<u32>)> {
    if value == "0" {
        return Ok((VirtioBlockOpts::default().sector_size, None));
    }
    let power_of_two = |text: &str| {
        text.parse::<u32>()
            .ok()
            .filter(|n| n.is_power_of_two())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "sectorsize '{value}': '{text}' is not a power of two"
                )
            })
    };
    let (logical, physical) = match value.split_once('/') {
        Some((logical, physical)) => (logical, Some(physical)),
        None => (value, None),
    };
    let logical = power_of_two(logical)?;
    anyhow::ensure!(
        (512..=65536).contains(&logical),
        "sectorsize '{value}': the logical size is not from 512 to 65536"
    );
    let Some(physical) = physical else {
        return Ok((logical, None));
    };
    let physical = power_of_two(physical)?;
    anyhow::ensure!(
        physical >= logical,
        "sectorsize '{value}': the physical size is less than the logical one"
    );
    Ok((logical, Some(physical)))
}

/// What a viona config asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VionaSpec<'a> {
    pub vnic: &'a str,
    /// Physical promiscuous mode, which a zone with MAC spoofing
    /// allowed needs.
    pub promiscphys: bool,
    /// `qpair=N`, the queue pairs to offer the guest. `None` leaves
    /// the count to the binary.
    pub qpair: Option<u16>,
}

/// Split a viona config into the VNIC name and its options.
///
/// An option this VMM does not have is passed over, as before. A
/// `qpair` that is not a count is refused, because the guest would
/// otherwise get a queue layout the operator did not ask for.
pub fn parse_viona_config(config: &str) -> anyhow::Result<VionaSpec<'_>> {
    let mut fields = config.split(',');
    let mut spec = VionaSpec {
        vnic: fields.next().unwrap_or(config),
        promiscphys: false,
        qpair: None,
    };
    for opt in fields {
        match opt.split_once('=') {
            None if opt == "promiscphys" => spec.promiscphys = true,
            Some(("promiscphys", "true")) => spec.promiscphys = true,
            Some(("qpair", n)) => {
                let pairs: u16 = n.parse().map_err(|_| {
                    anyhow::anyhow!("viona qpair '{n}' is not a count")
                })?;
                anyhow::ensure!(pairs >= 1, "viona qpair must be 1 or more");
                spec.qpair = Some(pairs);
            }
            _ => {}
        }
    }
    Ok(spec)
}

/// Parse a virtio-net-tap config: `path,mac=aa:bb:cc:dd:ee:ff`.
pub fn parse_tap_config(config: &str) -> anyhow::Result<(PathBuf, [u8; 6])> {
    let mut fields = config.split(',');
    let path = fields.next().unwrap_or("");
    anyhow::ensure!(!path.is_empty(), "virtio-net-tap requires a tap path");
    let mut mac = None;
    for opt in fields.filter(|o| !o.is_empty()) {
        if let Some(v) = opt.strip_prefix("mac=") {
            mac = Some(vmm_virtio::tap::parse_mac(v)?);
        } else {
            anyhow::bail!("virtio-net-tap: unknown option '{opt}'");
        }
    }
    let mac = mac
        .ok_or_else(|| anyhow::anyhow!("virtio-net-tap requires mac=<mac>"))?;
    Ok((PathBuf::from(path), mac))
}

/// Parse a virtio-console config, which is a socket path and nothing
/// else.
pub fn parse_console_config(config: &str) -> anyhow::Result<&str> {
    if config.is_empty() {
        anyhow::bail!("virtio-console requires a socket path");
    }
    let mut fields = config.split(',');
    let path = fields.next().unwrap_or(config);
    if let Some(opt) = fields.next() {
        // Rejecting unknown options stops a misspelled flag from
        // looking as though it were honored.
        anyhow::bail!("virtio-console takes no options, got '{}'", opt);
    }
    Ok(path)
}

/// Parse a virtio-vsock config: `path,cid=<n>`.
///
/// The CID has no default: two guests sharing one is a routing bug
/// that only shows up under load.
pub fn parse_vsock_config(config: &str) -> anyhow::Result<(PathBuf, u64)> {
    let mut fields = config.split(',');
    let path = fields.next().unwrap_or("");
    anyhow::ensure!(!path.is_empty(), "virtio-vsock requires a socket path");

    let mut cid: Option<u64> = None;
    for opt in fields.filter(|o| !o.is_empty()) {
        if let Some(v) = opt.strip_prefix("cid=") {
            cid =
                Some(v.parse().map_err(|_| {
                    anyhow::anyhow!("virtio-vsock: bad cid '{v}'")
                })?);
        } else {
            anyhow::bail!("virtio-vsock: unknown option '{opt}'");
        }
    }
    let cid =
        cid.ok_or_else(|| anyhow::anyhow!("virtio-vsock requires cid=<n>"))?;
    anyhow::ensure!(
        cid >= CID_GUEST_MIN,
        "virtio-vsock cid must be {CID_GUEST_MIN} or above, got {cid}"
    );
    Ok((PathBuf::from(path), cid))
}

/// Parse a virtio-fs config: `path[,tag=NAME][,ro][,queue-size=N]`.
///
/// The tag defaults to the last path component. virtio-fs has no older
/// configs to stay compatible with, so an unknown option is a hard
/// error, unlike the virtio-blk grammar.
pub fn parse_fs_config(config: &str) -> anyhow::Result<VirtioFsOpts> {
    let mut fields = config.split(',');
    let path = fields.next().unwrap_or("");
    if path.is_empty() {
        anyhow::bail!("virtio-fs requires a host directory path");
    }

    let mut opts = VirtioFsOpts {
        path: PathBuf::from(path),
        ..VirtioFsOpts::default()
    };
    let mut tag: Option<String> = None;

    for opt in fields.filter(|o| !o.is_empty()) {
        if let Some(v) = opt.strip_prefix("tag=") {
            tag = Some(v.to_string());
        } else if opt == "ro" {
            opts.read_only = true;
        } else if let Some(v) = opt.strip_prefix("queue-size=") {
            let n: u32 = v.parse().unwrap_or(0);
            if !(u32::from(FS_QUEUE_SIZE_MIN)..=u32::from(FS_QUEUE_SIZE_MAX))
                .contains(&n)
            {
                anyhow::bail!(
                    "virtio-fs queue-size must be {}..={}, got {}",
                    FS_QUEUE_SIZE_MIN,
                    FS_QUEUE_SIZE_MAX,
                    v
                );
            }
            opts.queue_size = n as u16;
        } else {
            anyhow::bail!("virtio-fs: unknown option '{}'", opt);
        }
    }

    opts.tag = match tag {
        Some(t) => t,
        None => opts
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    anyhow::ensure!(
        opts.tag.len() <= FS_TAG_LEN,
        "virtio-fs tag '{}' exceeds {} bytes",
        opts.tag,
        FS_TAG_LEN
    );
    Ok(opts)
}

/// Parse an ahci-cd config, which is an ISO path and nothing else.
///
/// Rejecting options prevents a read-only device from appearing to
/// honor a writable configuration.
pub fn parse_ahci_cd_path(config: &str) -> anyhow::Result<&str> {
    if config.is_empty() {
        anyhow::bail!("ahci-cd requires an ISO path");
    }
    let path = config.split(',').next().unwrap_or(config);
    if let Some(opt) = config.split(',').skip(1).find(|o| !o.is_empty()) {
        anyhow::bail!("ahci-cd takes no options, got '{}'", opt);
    }
    Ok(path)
}

/// What an `nvme` spec names.
#[derive(Debug, Clone)]
pub enum NvmeSpec<'a> {
    /// A disk file or zvol, in the virtio-blk grammar.
    File(&'a str, DiskOptions, NvmeIdentOpts),
    /// A MantaBlock volume, reached through the engine on this CN.
    MantaBlock(MantaBlockOpts),
}

/// C bhyve's `ser=` and `eui64=`. `ser=` replaces the serial number a
/// controller would report for its address; `eui64=` reports that
/// EUI-64 in place of the NGUID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvmeIdentOpts {
    pub serial: Option<String>,
    /// Never 0: C bhyve takes `eui64=0` as no value.
    pub eui64: Option<u64>,
}

/// An NVMe namespace on a MantaBlock volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MantaBlockOpts {
    /// The engine's Unix socket for the volume.
    pub socket: PathBuf,
    pub volume: uuid::Uuid,
    /// Take an engine whose writes are not durable when they complete.
    pub allow_volatile: bool,
    /// How long a completion thread polls before it sleeps, in µs.
    pub spin_us: Option<u32>,
    /// The ring shape the guest saw on the migration source, in the
    /// text form of `vmm_mantablock::RingShape`. A destination builds
    /// the disk from it and attaches only after the commit.
    pub ring_shape: Option<String>,
    pub ident: NvmeIdentOpts,
}

/// More would keep a CPU busy for little gain.
const MAX_SPIN_US: u32 = 10_000;

const MANTABLOCK_KEYS: [&str; 5] = [
    "mantablock=",
    "volume=",
    "allow-volatile",
    "spin-us=",
    "ring-shape=",
];

/// Parse an nvme config: `path[,ro][,nodelete]`, or
/// `mantablock=<socket>,volume=<uuid>[,allow-volatile][,spin-us=<n>]`
/// `[,ring-shape=<shape>]`. Either takes `[,ser=<serial>][,eui64=<n>]`.
///
/// The MantaBlock form is new, so an unknown option there is an error.
pub fn parse_nvme_config(config: &str) -> anyhow::Result<NvmeSpec<'_>> {
    anyhow::ensure!(!config.is_empty(), "nvme requires a disk path");
    if config.starts_with("mantablock=") {
        return parse_mantablock_config(config).map(NvmeSpec::MantaBlock);
    }
    // The file grammar ignores unknown options. Without this check a
    // misplaced ring option would boot the guest on the file instead.
    let mut parts = config.split(',');
    let path = parts.next().unwrap_or_default();
    let mut opts = DiskOptions::default();
    let mut ident = NvmeIdentOpts::default();
    for opt in parts {
        if MANTABLOCK_KEYS.iter().any(|k| opt.starts_with(k)) {
            anyhow::bail!("nvme: '{opt}' needs mantablock=<socket> first");
        }
        if !disk_option(&mut opts, opt) {
            nvme_ident_opt(&mut ident, opt)?;
        }
    }
    Ok(NvmeSpec::File(path, opts, ident.finish()))
}

/// Take `opt` into `ident` if it is `ser=` or `eui64=`, and say whether
/// it was.
fn nvme_ident_opt(
    ident: &mut NvmeIdentOpts,
    opt: &str,
) -> anyhow::Result<bool> {
    if let Some(v) = opt.strip_prefix("ser=") {
        anyhow::ensure!(ident.serial.is_none(), "nvme: ser= given twice");
        ident.serial = Some(v.to_string());
    } else if let Some(v) = opt.strip_prefix("eui64=") {
        anyhow::ensure!(ident.eui64.is_none(), "nvme: eui64= given twice");
        let eui64 = parse_c_u64(v).ok_or_else(|| {
            anyhow::anyhow!("nvme: eui64= takes a 64-bit number, got '{v}'")
        })?;
        ident.eui64 = Some(eui64);
    } else {
        return Ok(false);
    }
    Ok(true)
}

impl NvmeIdentOpts {
    /// A repeat of `eui64=0` is still a repeat, so zero is dropped only
    /// once every option is read.
    fn finish(mut self) -> Self {
        self.eui64 = self.eui64.filter(|&v| v != 0);
        self
    }
}

/// A number the way `strtoull(text, NULL, 0)` reads it: `0x` is hex, a
/// leading `0` octal, anything else decimal. Unlike strtoull, trailing
/// text, a sign or white space is refused rather than ignored.
fn parse_c_u64(text: &str) -> Option<u64> {
    let (digits, radix) = if let Some(hex) =
        text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))
    {
        (hex, 16)
    } else if text.len() > 1 && text.starts_with('0') {
        (&text[1..], 8)
    } else {
        (text, 10)
    };
    let all_digits =
        !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix));
    all_digits
        .then(|| u64::from_str_radix(digits, radix).ok())
        .flatten()
}

fn parse_mantablock_config(config: &str) -> anyhow::Result<MantaBlockOpts> {
    let mut socket: Option<PathBuf> = None;
    let mut volume: Option<uuid::Uuid> = None;
    let mut allow_volatile = false;
    let mut spin_us: Option<u32> = None;
    let mut ring_shape: Option<String> = None;
    let mut ident = NvmeIdentOpts::default();
    for opt in config.split(',') {
        if opt.is_empty() {
            anyhow::bail!("nvme: an empty mantablock option in '{config}'");
        } else if let Some(v) = opt.strip_prefix("mantablock=") {
            anyhow::ensure!(socket.is_none(), "nvme: mantablock= given twice");
            let path = PathBuf::from(v);
            // A relative path would resolve against the cwd of rshyve,
            // which the zone sets, not the operator.
            anyhow::ensure!(
                path.is_absolute(),
                "nvme: mantablock= needs an absolute socket path, got '{v}'"
            );
            socket = Some(path);
        } else if let Some(v) = opt.strip_prefix("volume=") {
            anyhow::ensure!(volume.is_none(), "nvme: volume= given twice");
            let id = uuid::Uuid::parse_str(v)
                .map_err(|_| anyhow::anyhow!("nvme: bad volume '{v}'"))?;
            anyhow::ensure!(!id.is_nil(), "nvme: the nil volume is not one");
            volume = Some(id);
        } else if opt == "allow-volatile" {
            allow_volatile = true;
        } else if let Some(v) = opt.strip_prefix("spin-us=") {
            anyhow::ensure!(spin_us.is_none(), "nvme: spin-us= given twice");
            let n = v
                .parse::<u32>()
                .ok()
                .filter(|&n| n <= MAX_SPIN_US)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "nvme: spin-us= takes 0 to {MAX_SPIN_US}, got '{v}'"
                    )
                })?;
            spin_us = Some(n);
        } else if let Some(v) = opt.strip_prefix("ring-shape=") {
            anyhow::ensure!(
                ring_shape.is_none(),
                "nvme: ring-shape= given twice"
            );
            anyhow::ensure!(!v.is_empty(), "nvme: an empty ring-shape=");
            ring_shape = Some(v.to_string());
        } else if !nvme_ident_opt(&mut ident, opt)? {
            anyhow::bail!("nvme: unknown mantablock option '{opt}'");
        }
    }
    Ok(MantaBlockOpts {
        socket: socket.ok_or_else(|| {
            anyhow::anyhow!("nvme requires mantablock=<socket>")
        })?,
        volume: volume.ok_or_else(|| {
            anyhow::anyhow!("nvme: mantablock= requires volume=<uuid>")
        })?,
        allow_volatile,
        spin_us,
        ring_shape,
        ident: ident.finish(),
    })
}

#[cfg(test)]
mod tests {
    use vmm_virtio::fs::FS_QUEUE_SIZE_DEFAULT;

    use super::*;

    #[test]
    fn a_spec_is_identified_by_driver_and_slot() {
        assert_eq!(device_id("4,virtio-blk,/disk"), "virtio-blk@4");
        assert_eq!(device_id("0"), "0");
        assert_eq!(device_id("0,"), "0");
    }

    #[test]
    fn split_needs_a_driver_and_a_bdf() {
        let (bdf, driver, config) =
            split("4,virtio-blk,/tmp/d.img,ro").expect("accepted");
        assert_eq!(bdf.dev(), 4);
        assert_eq!(driver, "virtio-blk");
        assert_eq!(config, "/tmp/d.img,ro");
        let (_, driver, config) = split("5,virtio-rnd").expect("accepted");
        assert_eq!((driver, config), ("virtio-rnd", ""));
        assert!(split("4").unwrap_err().to_string().contains("need slot"));
        assert!(split("notaslot,virtio-rnd")
            .unwrap_err()
            .to_string()
            .contains("invalid BDF"));
    }

    #[test]
    fn blk_config_path_only() {
        let (path, opts) =
            parse_blk_config("/dev/zvol/rdsk/tank/disk0").expect("a path");
        assert_eq!(path, "/dev/zvol/rdsk/tank/disk0");
        assert!(!opts.disk.read_only);
        assert_eq!(opts.sector_size, 512);
        assert_eq!(opts.num_queues, None);
    }

    #[test]
    fn blk_config_options() {
        let (path, opts) = parse_blk_config(
            "/tmp/d.img,ro,nodelete,sectorsize=4096,num-queues=2",
        )
        .expect("a valid config");
        assert_eq!(path, "/tmp/d.img");
        assert!(opts.disk.read_only);
        assert!(opts.disk.nodelete);
        assert_eq!(opts.sector_size, 4096);
        assert_eq!(opts.num_queues, Some(2));
    }

    /// C bhyve's virtio-blk takes `serial=` and `ser=`, and `serial=`
    /// wins wherever it stands.
    #[test]
    fn blk_config_takes_a_serial() {
        let (_, opts) = parse_blk_config("/d.img").expect("valid");
        assert_eq!(opts.serial, None);
        let (path, opts) =
            parse_blk_config("/d.img,ser=disk0,ro").expect("valid");
        assert_eq!(path, "/d.img");
        assert!(opts.disk.read_only);
        assert_eq!(opts.serial.as_deref(), Some("disk0"));
        let (_, opts) =
            parse_blk_config("/d.img,serial=a,ser=b").expect("valid");
        assert_eq!(opts.serial.as_deref(), Some("a"));
        let (_, opts) =
            parse_blk_config("/d.img,ser=b,serial=a").expect("valid");
        assert_eq!(opts.serial.as_deref(), Some("a"));
    }

    #[test]
    fn blk_config_rejects_out_of_range_values() {
        let (_, opts) = parse_blk_config("/tmp/d.img,num-queues=99")
            .expect("a count out of range is passed over");
        assert_eq!(opts.num_queues, None);
        for bad in [
            "",
            "x",
            "0/4096",
            "256",
            "777",
            "131072",
            "512/",
            "/4096",
            "512/x",
            "512/777",
            "512/8589934592",
            "4096/512",
            "131072/131072",
            "512/4096/4096",
        ] {
            let config = format!("/tmp/d.img,sectorsize={bad}");
            assert!(parse_blk_config(&config).is_err(), "{bad}");
        }
    }

    /// The form vmadm passes for a disk whose physical blocks are larger
    /// than its logical ones.
    #[test]
    fn blk_config_takes_a_physical_sector_size() {
        let sizes = |value: &str| {
            let config = format!("/d.img,sectorsize={value},ro");
            let (_, opts) = parse_blk_config(&config).expect("a valid size");
            assert!(opts.disk.read_only);
            (opts.sector_size, opts.physical_size)
        };
        assert_eq!(sizes("512/4096"), (512, Some(4096)));
        assert_eq!(sizes("4096/4096"), (4096, Some(4096)));
        assert_eq!(sizes("512/131072"), (512, Some(131072)));
        assert_eq!(sizes("4096"), (4096, None));
        assert_eq!(sizes("0"), (512, None));
        for (spec, given) in [
            ("4,virtio-blk,/d.img,sectorsize=512/4096,ro", true),
            ("4,virtio-blk,/d.img,sectorsize=4096", false),
            ("4,virtio-blk,/a/b.img", false),
        ] {
            assert_eq!(has_physical_sector_size(spec), given, "{spec}");
        }
    }

    #[test]
    fn viona_config_splits_name_and_promisc() {
        let parse = |config| {
            let spec = parse_viona_config(config).expect("a valid config");
            (spec.vnic, spec.promiscphys)
        };
        assert_eq!(parse("vnic0"), ("vnic0", false));
        assert_eq!(parse("vnic0,promiscphys"), ("vnic0", true));
        assert_eq!(parse("vnic0,promiscphys=true"), ("vnic0", true));
        // An unknown option must not turn promiscuous mode on.
        assert_eq!(parse("vnic0,mtu=9000"), ("vnic0", false));
    }

    #[test]
    fn viona_config_takes_a_queue_pair_count() {
        let qpair = |config| parse_viona_config(config).map(|s| s.qpair);
        assert_eq!(qpair("vnic0").expect("no count"), None);
        assert_eq!(qpair("vnic0,qpair=4").expect("a count"), Some(4));
        assert_eq!(
            qpair("vnic0,promiscphys,qpair=1").expect("a count"),
            Some(1)
        );
        // A count the guest cannot have must not fall back to the
        // default in silence.
        assert!(qpair("vnic0,qpair=0").is_err());
        assert!(qpair("vnic0,qpair=four").is_err());
        assert!(qpair("vnic0,qpair=").is_err());
    }

    #[test]
    fn console_config_is_a_path_and_nothing_else() {
        let err = parse_console_config("").expect_err("empty must fail");
        assert_eq!(err.to_string(), "virtio-console requires a socket path");
        let err = parse_console_config("/tmp/c.sock,rw")
            .expect_err("option must fail");
        assert_eq!(
            err.to_string(),
            "virtio-console takes no options, got 'rw'"
        );
        // A trailing comma is a typo, not an empty option list.
        let err = parse_console_config("/tmp/c.sock,")
            .expect_err("trailing comma must fail");
        assert_eq!(err.to_string(), "virtio-console takes no options, got ''");
        assert_eq!(
            parse_console_config("/tmp/c.sock").expect("path"),
            "/tmp/c.sock"
        );
    }

    #[test]
    fn tap_config_needs_a_path_and_a_mac() {
        let (path, mac) =
            parse_tap_config("/dev/tap3,mac=02:00:00:00:00:01").expect("ok");
        assert_eq!(path, PathBuf::from("/dev/tap3"));
        assert_eq!(mac, [2, 0, 0, 0, 0, 1]);
        for bad in [
            "",
            "/dev/tap3",
            ",mac=02:00:00:00:00:01",
            "/dev/tap3,mac=02:00:00:00:00:01,promisc",
        ] {
            assert!(parse_tap_config(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn vsock_config_needs_a_path_and_a_cid() {
        let (path, cid) = parse_vsock_config("/tmp/v.sock,cid=3").expect("ok");
        assert_eq!(path, PathBuf::from("/tmp/v.sock"));
        assert_eq!(cid, 3);
        assert!(parse_vsock_config("/tmp/v.sock").is_err());
    }

    /// 0, 1 and 2 are the hypervisor, loopback and host. A guest given
    /// one of them would collide with the host's own address.
    #[test]
    fn vsock_config_rejects_a_reserved_cid() {
        for cid in [0, 1, 2] {
            assert!(
                parse_vsock_config(&format!("/tmp/v.sock,cid={cid}")).is_err(),
                "accepted reserved cid {cid}"
            );
        }
        assert!(parse_vsock_config("/tmp/v.sock,cid=3").is_ok());
    }

    #[test]
    fn vsock_config_rejects_junk() {
        assert!(parse_vsock_config("").is_err());
        assert!(parse_vsock_config("/tmp/v.sock,cid=x").is_err());
        assert!(parse_vsock_config("/tmp/v.sock,cid=3,bogus").is_err());
        assert!(parse_vsock_config("/tmp/v.sock,tag=nope,cid=3").is_err());
    }

    #[test]
    fn fs_config_requires_a_path() {
        let err = parse_fs_config("").expect_err("empty config");
        assert_eq!(err.to_string(), "virtio-fs requires a host directory path");
    }

    #[test]
    fn fs_tag_defaults_to_the_last_path_component() {
        let opts = parse_fs_config("/export/shared").expect("parse");
        assert_eq!(opts.tag, "shared");
        assert_eq!(opts.path, PathBuf::from("/export/shared"));
        assert!(!opts.read_only);
        assert_eq!(opts.queue_size, FS_QUEUE_SIZE_DEFAULT);
    }

    #[test]
    fn fs_options_are_parsed() {
        let opts = parse_fs_config("/export/x,tag=data,ro,queue-size=256")
            .expect("parse");
        assert_eq!(opts.tag, "data");
        assert!(opts.read_only);
        assert_eq!(opts.queue_size, 256);
    }

    #[test]
    fn fs_oversized_tag_is_rejected() {
        let tag = "t".repeat(FS_TAG_LEN + 1);
        let err = parse_fs_config(&format!("/export/x,tag={tag}"))
            .expect_err("long tag");
        assert_eq!(
            err.to_string(),
            format!("virtio-fs tag '{tag}' exceeds {FS_TAG_LEN} bytes")
        );
    }

    #[test]
    fn fs_out_of_range_queue_size_is_rejected() {
        let err =
            parse_fs_config("/export/x,queue-size=4").expect_err("too small");
        assert_eq!(
            err.to_string(),
            "virtio-fs queue-size must be 8..=1024, got 4"
        );
    }

    #[test]
    fn fs_unknown_option_is_rejected() {
        let err = parse_fs_config("/export/x,dax").expect_err("unknown");
        assert_eq!(err.to_string(), "virtio-fs: unknown option 'dax'");
    }

    #[test]
    fn ahci_cd_is_a_path_and_nothing_else() {
        let error = parse_ahci_cd_path("").unwrap_err();
        assert_eq!(error.to_string(), "ahci-cd requires an ISO path");
        let error = parse_ahci_cd_path("/x.iso,rw").unwrap_err();
        assert_eq!(error.to_string(), "ahci-cd takes no options, got 'rw'");
        assert_eq!(parse_ahci_cd_path("/x.iso").expect("path"), "/x.iso");
    }

    const VOL: &str = "6c1e3b8e-2f43-4d0c-9a51-3f0f5b0d8a11";

    #[test]
    fn nvme_with_a_path_is_the_file_disk_it_always_was() {
        let spec =
            parse_nvme_config("/dev/zvol/rdsk/tank/d0,ro,nodelete,bogus")
                .expect("file");
        let NvmeSpec::File(path, opts, _) = spec else {
            panic!("not the file form: {spec:?}");
        };
        assert_eq!(path, "/dev/zvol/rdsk/tank/d0");
        assert!(opts.read_only);
        assert!(opts.nodelete);
        let error = parse_nvme_config("").unwrap_err();
        assert_eq!(error.to_string(), "nvme requires a disk path");
    }

    #[test]
    fn a_ring_option_after_a_path_is_refused() {
        for opt in ["mantablock=/s", "volume=x", "allow-volatile"] {
            let error = parse_nvme_config(&format!("/disk,{opt}")).unwrap_err();
            assert!(error.to_string().contains(opt), "{error}");
        }
    }

    #[test]
    fn nvme_on_a_mantablock_volume() {
        let config = format!("mantablock=/var/run/mb/{VOL}.sock,volume={VOL}");
        let spec = parse_nvme_config(&config).expect("ring");
        let NvmeSpec::MantaBlock(opts) = spec else {
            panic!("not the ring form: {spec:?}");
        };
        assert_eq!(
            opts.socket,
            PathBuf::from(format!("/var/run/mb/{VOL}.sock"))
        );
        assert_eq!(opts.volume.to_string(), VOL);
        assert!(!opts.allow_volatile);
        assert_eq!(opts.spin_us, None);

        let config =
            format!("mantablock=/s,volume={VOL},allow-volatile,spin-us=0");
        let spec = parse_nvme_config(&config).expect("ring");
        assert!(matches!(
            spec,
            NvmeSpec::MantaBlock(MantaBlockOpts {
                allow_volatile: true,
                spin_us: Some(0),
                ..
            })
        ));
    }

    #[test]
    fn a_mantablock_spec_is_strict() {
        let bad = [
            ("mantablock=/s".to_string(), "requires volume="),
            ("mantablock=s,volume=x".to_string(), "absolute"),
            (format!("mantablock=/s,volume={VOL},ro"), "unknown"),
            ("mantablock=/s,volume=nope".to_string(), "bad volume"),
            (
                "mantablock=/s,volume=00000000-0000-0000-0000-000000000000"
                    .to_string(),
                "nil",
            ),
            (format!("mantablock=/s,volume={VOL},volume={VOL}"), "twice"),
            (format!("mantablock=/s,mantablock=/t,volume={VOL}"), "twice"),
            (format!("mantablock=/s,volume={VOL},spin-us=10001"), "0 to"),
            (format!("mantablock=/s,volume={VOL},spin-us=-1"), "0 to"),
            (
                format!("mantablock=/s,volume={VOL},spin-us=5,spin-us=5"),
                "twice",
            ),
            (format!("mantablock=/s,,volume={VOL}"), "empty"),
            (format!("mantablock=/s,volume={VOL},"), "empty"),
        ];
        for (config, why) in bad {
            let error = parse_nvme_config(&config).unwrap_err().to_string();
            assert!(error.contains(why), "{config}: {error}");
        }
    }
    #[test]
    fn nvme_takes_c_bhyve_s_serial_and_eui64() {
        let spec =
            parse_nvme_config("/d,ro,ser=disk0,eui64=0x589cfc2000000001")
                .expect("file");
        let NvmeSpec::File(path, opts, ident) = spec else {
            panic!("not the file form: {spec:?}");
        };
        assert_eq!(path, "/d");
        assert!(opts.read_only);
        assert_eq!(ident.serial.as_deref(), Some("disk0"));
        assert_eq!(ident.eui64, Some(0x589c_fc20_0000_0001));

        let config = format!("mantablock=/s,volume={VOL},ser=a,eui64=17");
        let NvmeSpec::MantaBlock(opts) =
            parse_nvme_config(&config).expect("ring")
        else {
            panic!("not the ring form");
        };
        assert_eq!(
            opts.ident,
            NvmeIdentOpts {
                serial: Some("a".into()),
                eui64: Some(17),
            }
        );
    }

    /// strtoull(value, NULL, 0), as C bhyve reads `eui64=`.
    #[test]
    fn an_eui64_is_read_in_c_s_bases() {
        for (text, want) in [
            ("0x10", Some(16)),
            ("0X10", Some(16)),
            ("010", Some(8)),
            ("10", Some(10)),
            ("0", None),
            ("0x0", None),
        ] {
            let config = format!("/d,eui64={text}");
            let spec = parse_nvme_config(&config).expect("file");
            let NvmeSpec::File(_, _, ident) = spec else {
                panic!("not the file form");
            };
            assert_eq!(ident.eui64, want, "{text}");
        }
    }

    /// An identity the guest names its disks by is not a value to
    /// guess at.
    #[test]
    fn a_bad_or_repeated_identity_option_is_refused() {
        for config in [
            "/d,eui64=".to_string(),
            "/d,eui64=0x".to_string(),
            "/d,eui64=nope".to_string(),
            "/d,eui64=089".to_string(),
            "/d,eui64=0x10000000000000000".to_string(),
            "/d,ser=a,ser=b".to_string(),
            "/d,eui64=1,eui64=2".to_string(),
            format!("mantablock=/s,volume={VOL},eui64=nope"),
            format!("mantablock=/s,volume={VOL},ser=a,ser=b"),
        ] {
            assert!(parse_nvme_config(&config).is_err(), "{config}");
        }
    }
}
