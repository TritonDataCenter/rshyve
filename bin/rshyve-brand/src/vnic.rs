// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Create the zone's VNICs through libdladm.

use std::os::unix::fs::MetadataExt;

use anyhow::{anyhow, bail, Context, Result};
use dladm::{Handle, VnicSpec, CLASS_ETHERSTUB, CLASS_MISC, CLASS_PHYS};

use crate::net::{self, NicPlan};
use crate::run;
use crate::zonecfg::ZoneCfg;

const SYSINFO: &str = "/usr/bin/sysinfo";
const SYSINFO_CACHE: &str = "/tmp/.sysinfo.parsable";
const OVERLAY_RULES: &str = "/var/run/smartdc/networking/overlay_rules.json";
const DLADM: &str = "/usr/sbin/dladm";
const FLOWADM: &str = "/usr/sbin/flowadm";

/// `sysinfo -p` output. sysinfo keeps it in a root-only file in /tmp;
/// a file there that anyone else could have written is not believed.
fn sysinfo() -> Result<String> {
    if let Ok(meta) = std::fs::symlink_metadata(SYSINFO_CACHE) {
        if meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0 {
            if let Ok(text) = std::fs::read_to_string(SYSINFO_CACHE) {
                return Ok(text);
            }
        }
    }
    run::output(SYSINFO, &["-p"])
}

/// Make the overlay device a fabric VNIC sits on, unless another zone
/// on the same fabric network already did.
fn overlay(dl: &Handle, tag: &str, id: u32) -> Result<u32> {
    let link = format!("{tag}{id}");
    if let Some(found) = dl.link(None, &link)? {
        return Ok(found.link_id);
    }
    let rules = std::fs::read_to_string(OVERLAY_RULES)
        .with_context(|| format!("cannot read {OVERLAY_RULES}"))?;
    let rules: serde_json::Value = serde_json::from_str(&rules)
        .with_context(|| format!("cannot parse {OVERLAY_RULES}"))?;
    let rule = rules
        .get(tag)
        .and_then(|r| r.as_str())
        .filter(|r| !r.is_empty())
        .ok_or_else(|| anyhow!("no overlay rule named {tag}"))?;
    let id_text = id.to_string();
    let mut args = vec!["create-overlay"];
    args.extend(rule.split_ascii_whitespace());
    args.extend(["-v", &id_text, &link]);
    let created = run::run(DLADM, &args);
    // Another zone may have created it in the meantime.
    match (dl.link(None, &link)?, created) {
        (Some(found), _) => Ok(found.link_id),
        (None, Err(e)) => Err(e),
        (None, Ok(())) => bail!("overlay {link} is missing after its creation"),
    }
}

/// The link id of the link a VNIC goes on.
fn over_link(
    dl: &Handle,
    plan: &NicPlan,
    sysinfo_text: &mut Option<String>,
) -> Result<u32> {
    if let Some((tag, id)) = net::overlay_ref(&plan.global_nic) {
        return overlay(dl, tag, id);
    }
    if sysinfo_text.is_none() {
        *sysinfo_text = Some(sysinfo()?);
    }
    let text = sysinfo_text.as_deref().unwrap_or_default();
    if let Some(link) = net::tag_link(text, &plan.global_nic) {
        return dl.link(None, link)?.map(|l| l.link_id).ok_or_else(|| {
            anyhow!("NIC tag {} names missing link {link}", plan.global_nic)
        });
    }
    // Not a tag: the name of a physical link, an etherstub, or a
    // proteus port.
    match dl.link(None, &plan.global_nic)? {
        Some(l) if l.class == CLASS_PHYS || l.class == CLASS_ETHERSTUB => {
            Ok(l.link_id)
        }
        Some(l)
            if l.class == CLASS_MISC
                && net::is_proteus_port(&plan.global_nic) =>
        {
            Ok(l.link_id)
        }
        _ => bail!("undefined global NIC {}", plan.global_nic),
    }
}

fn mac_text(mac: &[u8; 6]) -> String {
    mac.map(|b| format!("{b:02x}")).join(":")
}

/// Set up the VNIC `temp_name` and give it to `zone`.
///
/// The zone gets it after everything that restricts it is in place. A
/// zone that was readied can be booted without the hook that calls this
/// running again.
fn configure(
    dl: &Handle,
    zone: &str,
    plan: &NicPlan,
    temp_name: &str,
    link_id: u32,
) -> Result<()> {
    for (name, values) in &plan.props {
        let values: Vec<&str> = values.iter().map(String::as_str).collect();
        dl.set_linkprop(link_id, name, &values)?;
    }
    let mac = match plan.mac {
        Some(mac) => mac,
        None => {
            // Keep the address the kernel chose, so the guest sees the
            // same one on every boot.
            let mac = dl.vnic_mac(link_id)?;
            run::run(
                run::ZONECFG,
                &[
                    "-z",
                    zone,
                    &format!(
                        "select net physical={}; set mac-addr={}; end; exit",
                        plan.name,
                        mac_text(&mac)
                    ),
                ],
            )?;
            mac
        }
    };
    dl.give_to_zone(link_id, zone)
        .context("cannot give the VNIC to the zone")?;
    dl.rename_link(zone, temp_name, &plan.name)
        .context("cannot rename the VNIC")?;
    for port in &plan.blocked_ports {
        run::run(
            FLOWADM,
            &[
                "add-flow",
                "-t",
                "-l",
                &plan.name,
                "-z",
                zone,
                "-a",
                &format!("transport=tcp,remote_port={port}"),
                "-p",
                "maxbw=0",
                &net::flow_name(&mac, *port),
            ],
        )?;
    }
    Ok(())
}

pub fn setup(log: &slog::Logger, zone: &str, cfg: &ZoneCfg) -> Result<()> {
    let Some(plans) = net::plan(cfg)? else {
        return Ok(());
    };
    if plans.is_empty() {
        return Ok(());
    }
    let dl = Handle::open().context("cannot open libdladm")?;
    let mut sysinfo_text = None;
    for (index, plan) in plans.iter().enumerate() {
        // Whoever created the zone may have made the VNIC already.
        if dl.link(Some(zone), &plan.name)?.is_some() {
            continue;
        }
        let over = over_link(&dl, plan, &mut sysinfo_text)
            .with_context(|| format!("VNIC {}", plan.name))?;
        // Two zones booting at once both want a "net0". The VNIC is
        // made under a name of its own and renamed once it is in the
        // zone.
        let temp_name = format!("tmp{}n{index}", std::process::id());
        let props = format!("mtu={}", plan.mtu);
        let link_id = dl
            .create_vnic(&VnicSpec {
                name: &temp_name,
                over,
                mac: plan.mac,
                vlan: plan.vlan,
                props: &props,
            })
            .with_context(|| {
                format!(
                    "cannot create VNIC {} (global NIC {})",
                    plan.name, plan.global_nic
                )
            })?;
        if let Err(e) = configure(&dl, zone, plan, &temp_name, link_id) {
            remove_half_made(log, &dl, zone, plan, &temp_name, link_id);
            return Err(e.context(format!("VNIC {}", plan.name)));
        }
    }
    Ok(())
}

/// Delete a VNIC that `configure` failed on, wherever it got to.
fn remove_half_made(
    log: &slog::Logger,
    dl: &Handle,
    zone: &str,
    plan: &NicPlan,
    temp_name: &str,
    link_id: u32,
) {
    // A link with flows cannot be deleted.
    if !plan.blocked_ports.is_empty() {
        remove_nic_flows(log, zone, &plan.name);
    }
    let removed = dl
        .link(Some(zone), &plan.name)
        .and_then(|found| match found {
            // The global zone may have a link of that name.
            Some(l) if l.link_id == link_id => {
                dl.rename_link(zone, &plan.name, temp_name)
            }
            _ => Ok(()),
        })
        .and_then(|()| dl.take_back(link_id))
        .and_then(|()| dl.delete_vnic(link_id));
    if let Err(e) = removed {
        slog::warn!(log, "half-made VNIC left behind";
            "nic" => &plan.name, "error" => %e);
    }
}

fn remove_nic_flows(log: &slog::Logger, zone: &str, nic: &str) {
    if let Err(e) =
        run::run(FLOWADM, &["remove-flow", "-t", "-z", zone, "-l", nic])
    {
        slog::warn!(log, "cannot remove flows"; "nic" => nic, "error" => %e);
    }
}

/// Remove the port-blocking flows before the zone's links go away.
pub fn remove_flows(log: &slog::Logger, zone: &str, cfg: &ZoneCfg) {
    for nic in cfg.nets() {
        if cfg.net(nic, "blocked-outgoing-ports").is_some() {
            remove_nic_flows(log, zone, nic);
        }
    }
}
