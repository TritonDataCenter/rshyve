// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Metrics snapshots for the two control socket formats.
use super::VmController;
use slog::Logger;
use std::sync::Arc;

pub(super) fn response(
    ctrl: &VmController,
    prometheus: bool,
    log: &Logger,
) -> serde_json::Result<Vec<u8>> {
    let mut cpus: Vec<_> = ctrl
        .vcpu_metrics
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, v)| (i as u32, v))
        .collect();
    if let Some(slots) = &ctrl.hotplug.cpu {
        cpus.extend(slots.added_metrics());
    }
    #[cfg(not(target_os = "freebsd"))]
    let read = |id| {
        ctrl.hdl
            .kernel_counters(id)
            .inspect_err(|err| report_counter_error(log, id, err))
            .ok()
    };
    #[cfg(target_os = "freebsd")]
    let read = |_| {
        let _ = log;
        None::<[(&str, u64); 0]>
    };
    render_metrics(ctrl.start_time.elapsed().as_secs(), &cpus, prometheus, read)
}

#[cfg(not(target_os = "freebsd"))]
fn report_counter_error(log: &Logger, id: i32, error: &std::io::Error) {
    use std::sync::LazyLock;
    use std::time::Duration;
    use vmm_core::ratelimit::TokenBucket;
    static WARNINGS: LazyLock<TokenBucket> =
        LazyLock::new(|| TokenBucket::new(1, Duration::from_secs(60)));
    if WARNINGS.take() {
        slog::warn!(log, "kernel counters unavailable"; "vcpu" => id, "error" => %error);
    }
}

struct CounterMap<I>(I);

impl<I> serde::Serialize for CounterMap<I>
where
    I: Clone + IntoIterator<Item = (&'static str, u64)>,
{
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.clone())
    }
}

fn render_metrics<I: Clone + IntoIterator<Item = (&'static str, u64)>>(
    uptime: u64,
    cpus: &[(u32, Arc<vmm_core::metrics::VcpuMetrics>)],
    prometheus: bool,
    sample: impl Fn(i32) -> Option<I>,
) -> serde_json::Result<Vec<u8>> {
    use std::fmt::Write;
    if prometheus {
        let mut out = format!(
            "# HELP vmm_uptime_seconds VMM uptime\n\
             # TYPE vmm_uptime_seconds gauge\n\
             vmm_uptime_seconds {uptime}\n"
        );
        for (id, metrics) in cpus {
            out.push_str(&metrics.to_prometheus(*id as i32));
            for (name, value) in sample(*id as i32).into_iter().flatten() {
                writeln!(
                    out,
                    "vmm_kernel_vcpu_{name}_total{{vcpu=\"{id}\"}} {value}"
                )
                .expect("writing to a String");
            }
        }
        return Ok(out.into_bytes());
    }

    let mut out =
        format!(r#"{{"success":true,"uptime_secs":{uptime},"vcpus":["#);
    for (i, (id, metrics)) in cpus.iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        out.push_str(&metrics.to_json(*id as i32));
    }
    out.push_str(r#"],"kernel":"#);
    let mut buf = out.into_bytes();
    // Stream each CPU directly so large scrapes need no per-vCPU maps.
    use serde::ser::{SerializeMap, Serializer};
    let mut serializer = serde_json::Serializer::new(&mut buf);
    let mut kernel = serializer.serialize_map(None)?;
    for (id, _) in cpus {
        if let Some(stats) = sample(*id as i32) {
            kernel.serialize_entry(id, &CounterMap(stats))?;
        }
    }
    kernel.end()?;
    buf.push(b'}');
    Ok(buf)
}

#[test]
fn metrics_preserve_sparse_ids_and_omit_failed_samples() {
    let cpus = [(0, Arc::default()), (4, Arc::default())];
    let read = |id| (id == 4).then(|| vec![("exits", 27)]);
    let json: serde_json::Value =
        serde_json::from_slice(&render_metrics(3, &cpus, false, read).unwrap())
            .unwrap();
    assert_eq!(json["kernel"]["4"]["exits"], 27);
    assert!(json["kernel"].get("0").is_none());
    assert_eq!(json["vcpus"][1]["vcpu"], 4);
    let text = String::from_utf8(render_metrics(3, &cpus, true, read).unwrap())
        .unwrap();
    assert!(text.contains("vmm_kernel_vcpu_exits_total{vcpu=\"4\"} 27"));
    assert_eq!(text.matches("vmm_kernel_").count(), 1);
}
