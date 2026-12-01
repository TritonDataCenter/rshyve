// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The device state a snapshot carries: the host port allocator.

use std::sync::Arc;

use vmm_core::mem::PhysMap;
use vmm_devices::lifecycle::{
    DeviceStateError, SoundMigrateState, VirtioDeviceMigrateState,
    VsockMigrateState,
};

use super::tests::test_vsock;
use crate::VirtioDevice;

fn host_ports(vsock: &super::VirtioVsock, n: usize) -> Vec<u32> {
    (0..n)
        .map(|_| {
            vsock
                .shared
                .mux
                .reserve_host_connect(1)
                .expect("a free slot")
                .host_port
        })
        .collect()
}

/// The restored guest still holds the saved device's connections, so
/// a new one on any of their host ports would be refused with a RST.
#[test]
fn a_restored_device_hands_out_no_port_the_saved_one_did() {
    let (_dir, saved) = test_vsock(Arc::new(PhysMap::new()));
    let used = host_ports(&saved, 4);
    let state = saved.export_device_state().expect("export");
    assert!(matches!(
        state,
        Some(VirtioDeviceMigrateState::Vsock(VsockMigrateState { .. }))
    ));

    let (_dir2, restored) = test_vsock(Arc::new(PhysMap::new()));
    restored
        .restore_device_state(state.as_ref(), &PhysMap::new())
        .expect("restore");
    let fresh = host_ports(&restored, 4);
    let highest = *used.iter().max().expect("ports");
    assert!(
        fresh.iter().all(|p| *p > highest),
        "saved {used:?}, restored handed out {fresh:?}"
    );
}

/// A snapshot from a device that kept no state restores as before.
#[test]
fn a_payload_without_vsock_state_starts_from_the_bottom() {
    let (_dir, fresh) = test_vsock(Arc::new(PhysMap::new()));
    let first = host_ports(&fresh, 1);

    let (_dir2, restored) = test_vsock(Arc::new(PhysMap::new()));
    restored
        .restore_device_state(None, &PhysMap::new())
        .expect("restore");
    assert_eq!(host_ports(&restored, 1), first);
}

#[test]
fn another_devices_state_is_refused() {
    let (_dir, vsock) = test_vsock(Arc::new(PhysMap::new()));
    let sound = VirtioDeviceMigrateState::Sound(SoundMigrateState::default());
    let err = vsock
        .restore_device_state(Some(&sound), &PhysMap::new())
        .expect_err("a sound payload");
    assert!(matches!(err, DeviceStateError::WrongKind { .. }), "{err}");
}

/// A port below the ephemeral range would hand out ports a host
/// service may own.
#[test]
fn a_host_port_below_the_ephemeral_range_is_refused() {
    let (_dir, vsock) = test_vsock(Arc::new(PhysMap::new()));
    let low = VirtioDeviceMigrateState::Vsock(VsockMigrateState {
        next_host_port: 22,
    });
    let err = vsock
        .restore_device_state(Some(&low), &PhysMap::new())
        .expect_err("a low port");
    assert!(matches!(err, DeviceStateError::Invalid(_)), "{err}");
}

/// The last port wraps to the bottom of the range, not to port 0.
#[test]
fn the_host_port_after_the_last_wraps_to_the_range_base() {
    let (_dir, vsock) = test_vsock(Arc::new(PhysMap::new()));
    let first = host_ports(&vsock, 1)[0];
    let (_dir2, top) = test_vsock(Arc::new(PhysMap::new()));
    let state = VirtioDeviceMigrateState::Vsock(VsockMigrateState {
        next_host_port: u32::MAX,
    });
    top.restore_device_state(Some(&state), &PhysMap::new())
        .expect("restore");
    assert_eq!(host_ports(&top, 2), vec![u32::MAX, first]);
}
