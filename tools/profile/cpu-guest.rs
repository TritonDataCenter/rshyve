// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Standalone Linux x86-64 initramfs for a four-vCPU shootdown test.
//! Build with rustc as described in README.md.

fn p99(samples: &mut [u64]) -> u64 {
    samples.sort_unstable();
    samples[samples.len() * 99 / 100]
}

#[test]
fn upper_percentile_of_unsorted_samples() {
    assert_eq!(p99(&mut [4]), 4);
    let mut samples: Vec<_> = (0..200).rev().collect();
    assert_eq!(p99(&mut samples), 198);
}

#[cfg(not(test))]
fn main() {
    use std::arch::x86_64::__cpuid_count;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    extern "C" {
        fn mprotect(p: *mut u8, n: usize, prot: i32) -> i32;
        fn sched_setaffinity(pid: i32, size: usize, mask: *const u64) -> i32;
    }

    fn allow(mask: u64) {
        // SAFETY: pid zero selects this thread. The mask lives for the call.
        let rc = unsafe { sched_setaffinity(0, size_of::<u64>(), &mask) };
        assert_eq!(rc, 0, "guest needs CPUs 0 through 3");
    }

    const PAGE: usize = 4096;
    let mut backing = vec![1u8; 2 * PAGE];
    let base = backing.as_mut_ptr();
    let page = base.wrapping_add(base.align_offset(PAGE));
    for cpu in 0..4 {
        allow(1 << cpu);
        let a = __cpuid_count(1, 0).ecx;
        let b = __cpuid_count(7, 0).ebx;
        println!(
            "CPUTEST cpu={cpu} pcid={} invpcid={} x2apic={}",
            (a >> 17) & 1,
            (b >> 10) & 1,
            (a >> 21) & 1
        );
    }
    allow(15);
    thread::sleep(Duration::from_secs(2));

    const WORKERS: usize = 3;
    let ready = std::sync::Barrier::new(WORKERS + 1);
    let run = AtomicBool::new(true);
    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                ready.wait();
                while run.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            });
        }
        // Exclude worker startup and require all three peers to be present
        // before timing the first permission change.
        ready.wait();
        println!("CPUTEST ready workers={WORKERS}");
        for round in 0..4 {
            let start = Instant::now();
            let mut times = Vec::new();
            while start.elapsed() < Duration::from_millis(1200) {
                let t = Instant::now();
                // SAFETY: one aligned page lies entirely inside backing.
                // Only this thread uses it and restores RW before writing.
                unsafe {
                    assert_eq!(mprotect(page, PAGE, 1), 0);
                    assert_eq!(mprotect(page, PAGE, 3), 0);
                    page.write_volatile(3);
                }
                times.push(t.elapsed().as_nanos() as u64);
            }
            let rate = times.len() as f64 / start.elapsed().as_secs_f64();
            println!(
                "CPUTEST round={round} ops={rate:.0} p99_ns={}",
                p99(&mut times)
            );
        }
        run.store(false, Ordering::Relaxed);
    });
    println!("CPUTEST done");
    // Keep PID 1 alive until the control socket stops the VM.
    loop {
        thread::park();
    }
}
