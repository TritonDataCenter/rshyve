// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! fw_cfg boot-order generation from PCI device specifications.

use std::collections::BTreeMap;

use anyhow::{ensure, Context};

/// Remove any `bootindex=N` token from a `-s` spec, returning the
/// cleaned spec and the parsed index.
///
/// # Errors
///
/// Returns an error if the index is not an integer in `1..=255`, or if the
/// specification contains more than one `bootindex` token.
pub fn strip_bootindex(spec: &str) -> anyhow::Result<(String, Option<u8>)> {
    let mut fields = Vec::new();
    let mut bootindex = None;

    for field in spec.split(',') {
        let Some(raw_index) = field.strip_prefix("bootindex=") else {
            fields.push(field);
            continue;
        };

        ensure!(
            bootindex.is_none(),
            "multiple bootindex values in PCI slot spec '{spec}'",
        );
        let index = raw_index.parse::<u8>().with_context(|| {
            format!("invalid bootindex '{raw_index}' in PCI slot spec '{spec}'")
        })?;
        ensure!(
            index != 0,
            "bootindex must be in 1..=255 in PCI slot spec '{spec}'",
        );
        bootindex = Some(index);
    }

    Ok((fields.join(","), bootindex))
}

/// Build the fw_cfg `bootorder` payload from the `-s` specs, or `None`
/// when no spec has a `bootindex`.
///
/// The firmware's reader is edk2's `QemuBootOrderLib`. It ignores the
/// whole file unless the last byte is NUL, and it reads the numbers after
/// `@` as hexadecimal. It also deletes the boot entry of every PCI disk
/// that the file does not name, so a VM that asked for no order must get
/// no file.
///
/// # Errors
///
/// Returns an error if a boot index is invalid or duplicated, or if the PCI
/// address in an indexed specification is invalid.
pub fn build_bootorder(specs: &[String]) -> anyhow::Result<Option<Vec<u8>>> {
    let mut indexed = BTreeMap::new();

    for spec in specs {
        let (cleaned_spec, bootindex) = strip_bootindex(spec)?;
        let Some(index) = bootindex else {
            continue;
        };
        let bdf_field = cleaned_spec.split(',').next().unwrap_or("");
        let bdf = vmm_machine::parse_bdf(bdf_field).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid BDF '{bdf_field}' in PCI slot spec '{spec}'"
            )
        })?;

        if let Some((first_spec, _)) = indexed.get(&index) {
            anyhow::bail!(
                "duplicate bootindex {index} in PCI slot specs '{first_spec}' and '{spec}'",
            );
        }
        indexed.insert(index, (spec, bdf));
    }

    if indexed.is_empty() {
        return Ok(None);
    }

    let mut payload = Vec::new();
    for (_, (_, bdf)) in indexed {
        let entry =
            format!("/pci@i0cf8/pci@{:x},{:x}\n", bdf.dev(), bdf.func());
        payload.extend_from_slice(entry.as_bytes());
    }
    payload.push(0);
    Ok(Some(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn no_bootindex_publishes_no_order() {
        let result = build_bootorder(&specs(&["4,nvme,/disk"])).unwrap();
        assert_eq!(result, None);
    }

    /// `-s` takes a decimal slot and the firmware reads a hexadecimal one.
    #[test]
    fn a_slot_past_nine_is_written_in_hex() {
        let result =
            build_bootorder(&specs(&["0:31:7,nvme,/d,bootindex=1"])).unwrap();
        assert_eq!(result.unwrap(), b"/pci@i0cf8/pci@1f,7\n\0");
    }

    #[test]
    fn single_bootindex_emits_that_slot() {
        let result =
            build_bootorder(&specs(&["5,nvme,/iso,bootindex=1"])).unwrap();
        assert_eq!(result.unwrap(), b"/pci@i0cf8/pci@5,0\n\0");
    }

    #[test]
    fn two_devices_ordered_by_index() {
        let result = build_bootorder(&specs(&[
            "5,nvme,/iso,ro,bootindex=1",
            "4,nvme,/disk,bootindex=2",
        ]))
        .unwrap();
        assert_eq!(
            result.unwrap(),
            b"/pci@i0cf8/pci@5,0\n/pci@i0cf8/pci@4,0\n\0",
        );
    }

    #[test]
    fn duplicate_bootindex_is_error() {
        let result = build_bootorder(&specs(&[
            "5,nvme,/iso,bootindex=1",
            "4,nvme,/disk,bootindex=1",
        ]));
        let error = result.unwrap_err().to_string();
        assert!(error.contains("5,nvme,/iso,bootindex=1"));
        assert!(error.contains("4,nvme,/disk,bootindex=1"));
    }

    #[test]
    fn bootindex_zero_is_error() {
        assert!(strip_bootindex("4,nvme,/disk,bootindex=0").is_err());
    }

    #[test]
    fn bootindex_non_numeric_is_error() {
        assert!(strip_bootindex("4,nvme,/disk,bootindex=first").is_err());
    }

    #[test]
    fn bootindex_out_of_range_is_error() {
        assert!(strip_bootindex("4,nvme,/disk,bootindex=256").is_err());
    }

    #[test]
    fn two_bootindex_tokens_in_one_spec_is_error() {
        assert!(
            strip_bootindex("4,nvme,/disk,bootindex=1,bootindex=2").is_err()
        );
    }

    #[test]
    fn bootindex_is_stripped_from_device_config() {
        let (cleaned, index) =
            strip_bootindex("4,nvme,/disk,bootindex=2").unwrap();
        assert_eq!(cleaned, "4,nvme,/disk");
        assert_eq!(index, Some(2));
    }

    #[test]
    fn bootindex_stripped_mid_config() {
        let (cleaned, index) =
            strip_bootindex("5,nvme,/iso,bootindex=1,ro").unwrap();
        assert_eq!(cleaned, "5,nvme,/iso,ro");
        assert_eq!(index, Some(1));
    }

    #[test]
    fn spec_without_bootindex_is_unchanged() {
        let original = "5,nvme,/iso,ro";
        let (cleaned, index) = strip_bootindex(original).unwrap();
        assert_eq!(cleaned, original);
        assert_eq!(index, None);
    }

    /// The firmware boots a MantaBlock disk by its slot, like any NVMe
    /// disk, and the spec that reaches the device parser is the ring form.
    #[test]
    fn a_mantablock_disk_boots_by_its_bootindex() {
        let mb = "4,nvme,mantablock=/var/run/mb/v.sock,\
                  volume=6f1c3a52-6a51-4c5e-9d3b-0b8f8e0c2a11,bootindex=1";
        let all = specs(&[mb, "5,ahci-cd,/install.iso,bootindex=2"]);
        assert_eq!(
            build_bootorder(&all).unwrap().unwrap(),
            b"/pci@i0cf8/pci@4,0\n/pci@i0cf8/pci@5,0\n\0"
        );
        let (clean, index) = strip_bootindex(mb).unwrap();
        assert_eq!(index, Some(1));
        let (bdf, driver, config) =
            vmm_machine::devspec::split(&clean).unwrap();
        assert_eq!((bdf.dev(), driver), (4, "nvme"));
        assert!(matches!(
            vmm_machine::devspec::parse_nvme_config(config),
            Ok(vmm_machine::devspec::NvmeSpec::MantaBlock(_))
        ));
    }

    #[test]
    fn bootindex_with_explicit_func() {
        let result =
            build_bootorder(&specs(&["0:5:1,nvme,/iso,bootindex=1"])).unwrap();
        assert_eq!(result.unwrap(), b"/pci@i0cf8/pci@5,1\n\0");
    }
}
