// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A device with more than one queue pair: the rings the kernel is
//! given, the control queue userspace serves, and the pairs in use.

use std::sync::Arc;

use vmm_core::mem::PhysMap;
use vmm_core::rings::RingGate;
use vmm_devices::lifecycle::{
    NetMigrateState, VirtioDeviceMigrateState, VsockMigrateState,
};
use vmm_devices::Lifecycle;

use super::device::{addressed_queue, device_with, TEST_MAC};
use super::errors::wired_interrupt;
use super::{cleared, null_log, steps_of, Op, Step, Steps, TestLink};
use crate::bits::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};
use crate::pci::intr::BackendIntr;
use crate::queue::{VirtQueue, VirtqDesc};
use crate::viona::poll::deliver_pending;
use crate::viona::{
    RingState, VirtioViona, MAX_QUEUE_PAIRS, NET_QUEUE_SIZE,
    VIRTIO_NET_F_CTRL_VQ, VIRTIO_NET_F_MAC, VIRTIO_NET_F_MQ,
};
use crate::VirtioDevice;

const PAIRS: u16 = 4;
const RINGS: u16 = PAIRS * 2;
/// Where a driver that accepted `MQ` finds the control queue.
const CTRL: u16 = RINGS;

/// What a multiqueue driver accepts.
const MQ: u64 =
    (VIRTIO_NET_F_MAC | VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_MQ) as u64;
/// A driver that takes the control queue and stays on one pair.
const CTRL_ONLY: u64 = (VIRTIO_NET_F_MAC | VIRTIO_NET_F_CTRL_VQ) as u64;

const CLASS_MQ: u8 = 4;
const PAIRS_SET: u8 = 0;
const OK: u8 = 0;
const ERR: u8 = 1;
/// What the answer byte holds before the device writes it.
const UNANSWERED: u8 = 0xFF;

const MEM: u64 = 0x1_0000;
const MEM_SIZE: usize = 0x4000;
const DESC: u64 = MEM;
const AVAIL: u64 = MEM + 0x1000;
const USED: u64 = MEM + 0x2000;
const REQUEST: u64 = MEM + 0x3000;
const ACK: u64 = MEM + 0x3100;
const CTRL_SIZE: u16 = 8;

fn mq_device(link: TestLink) -> VirtioViona {
    VirtioViona::with_link(
        Arc::new(link),
        TEST_MAC,
        VIRTIO_NET_F_MAC,
        PAIRS,
        RingGate::new(),
    )
    .expect("a fresh device joins the gate")
}

/// A device whose driver accepted `features`, with the calls so far
/// forgotten.
fn driven(steps: &Steps, link: TestLink, features: u64) -> VirtioViona {
    let device = mq_device(link);
    VirtioDevice::set_features(&device, features);
    steps.lock().expect("steps lock").clear();
    device
}

/// The same, with every ring programmed.
fn running(steps: &Steps, link: TestLink) -> VirtioViona {
    let device = driven(steps, link, MQ);
    device
        .inner
        .lock()
        .expect("viona lock")
        .ring_state
        .fill(RingState::Ready);
    device
}

fn write(physmap: &PhysMap, gpa: u64, bytes: &[u8]) {
    physmap
        .lookup(gpa, bytes.len())
        .expect("mapped")
        .write_bytes(bytes)
        .expect("guest memory takes the write");
}

fn read<const N: usize>(physmap: &PhysMap, gpa: u64) -> [u8; N] {
    let mut out = [0u8; N];
    physmap
        .lookup(gpa, N)
        .expect("mapped")
        .read_bytes(&mut out)
        .expect("guest memory gives the bytes");
    out
}

/// Guest memory holding one control command: `request` as one
/// readable descriptor, then one writable byte for the answer.
fn guest_with(request: &[u8]) -> PhysMap {
    let physmap = PhysMap::new_anon(MEM, MEM_SIZE).expect("guest memory");
    write(&physmap, REQUEST, request);
    write(&physmap, ACK, &[UNANSWERED]);
    for (idx, desc) in [
        VirtqDesc {
            addr: REQUEST,
            len: request.len() as u32,
            flags: VRING_DESC_F_NEXT,
            next: 1,
        },
        VirtqDesc {
            addr: ACK,
            len: 1,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        },
    ]
    .into_iter()
    .enumerate()
    {
        physmap
            .lookup(DESC + idx as u64 * 16, 16)
            .expect("mapped descriptor")
            .write(&desc)
            .expect("write descriptor");
    }
    // One entry in the available ring, naming descriptor 0.
    write(&physmap, AVAIL + 4, &0u16.to_le_bytes());
    write(&physmap, AVAIL + 2, &1u16.to_le_bytes());
    physmap
}

/// Send `request` on queue `ctrl` and give back the answer byte, the
/// used index and whether the device asked for an interrupt.
fn command(device: &VirtioViona, ctrl: u16, request: &[u8]) -> (u8, u16, bool) {
    let physmap = guest_with(request);
    let mut queues: Vec<VirtQueue> =
        (0..=CTRL).map(|_| VirtQueue::new(CTRL_SIZE)).collect();
    queues[usize::from(ctrl)].set_addr_modern(DESC, AVAIL, USED);

    let raise = VirtioDevice::notify_queue(device, ctrl, &mut queues, &physmap);

    let [ack] = read::<1>(&physmap, ACK);
    let used = u16::from_le_bytes(read::<2>(&physmap, USED + 2));
    (ack, used, raise)
}

fn pairs_set(pairs: u16) -> [u8; 4] {
    let [lo, hi] = pairs.to_le_bytes();
    [CLASS_MQ, PAIRS_SET, lo, hi]
}

#[test]
fn the_kernel_is_given_the_pairs_once_when_the_device_is_built() {
    // The kernel builds every ring again when the count changes, and
    // refuses unless all of them are reset. A fresh link is the one
    // moment that is certain.
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps));

    assert_eq!(steps_of(&steps), [Step::SetPairs(PAIRS)]);
    assert_eq!(device.queue_count(), usize::from(RINGS) + 1);
}

/// The binary builds the transport this way. Every queue of every
/// pair has to be one the driver can select, and the control queue
/// after them.
#[test]
fn the_transport_has_a_queue_for_every_ring_and_the_control_queue() {
    use vmm_core::common::RWOp;
    use vmm_core::common::{ReadOp, WriteOp};
    use vmm_core::mmio::MmioBus;
    use vmm_core::pio::PioBus;
    use vmm_devices::pci::device::PciDevice;
    use vmm_devices::pci::msix::MsiSink;
    use vmm_devices::pci::BarN;

    struct NullSink;
    impl MsiSink for NullSink {
        fn send(&self, _addr: u64, _data: u64) {}
    }

    let steps = Steps::default();
    let device = VirtioViona::with_link(
        Arc::new(TestLink::new(&steps)),
        TEST_MAC,
        VIRTIO_NET_F_MAC,
        MAX_QUEUE_PAIRS,
        RingGate::new(),
    )
    .expect("a fresh device joins the gate");
    let ctrl = MAX_QUEUE_PAIRS * 2;

    let transport = crate::attach::viona_transport(
        device,
        None,
        Arc::new(PhysMap::new()),
        Arc::new(PioBus::new()),
        Arc::new(MmioBus::new()),
        Arc::new(NullSink),
    );

    let size_of = |queue: u16| {
        let select = queue.to_le_bytes();
        let wo = WriteOp::from_buf(&select);
        transport.bar_rw(
            BarN::BAR0,
            usize::from(crate::bits::LEGACY_REG_QUEUE_SELECT),
            RWOp::Write(&wo),
        );
        let mut ro = ReadOp::new(2);
        transport.bar_rw(
            BarN::BAR0,
            usize::from(crate::bits::LEGACY_REG_QUEUE_SIZE),
            RWOp::Read(&mut ro),
        );
        u16::from_le_bytes([ro.buf()[0], ro.buf()[1]])
    };
    assert_eq!(size_of(ctrl - 1), NET_QUEUE_SIZE);
    assert_eq!(size_of(ctrl), NET_QUEUE_SIZE);
    assert_eq!(size_of(ctrl + 1), 0, "a queue the device does not have");
}

#[test]
fn a_device_with_one_pair_sends_no_pair_command() {
    // An older kernel has neither command, and a one-pair device has
    // to run on it as it always did.
    let steps = Steps::default();
    let device = device_with(Arc::new(TestLink::new(&steps)));

    VirtioDevice::set_features(&device, u64::from(VIRTIO_NET_F_MAC));
    VirtioDevice::reset(&device);

    assert!(!steps_of(&steps)
        .iter()
        .any(|s| matches!(s, Step::SetPairs(_) | Step::SetUsePairs(_))));
    assert_eq!(device.queue_count(), 2);
    assert_eq!(device.config_size(), 8);
    assert_eq!(
        device.device_features()
            & u64::from(VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_MQ),
        0,
    );
    assert_eq!(VirtioDevice::export_device_state(&device), Ok(None));
}

#[test]
fn a_kernel_that_refuses_the_pairs_fails_the_device() {
    // The transport is sized from the pairs. A device that went on
    // with one pair in the kernel would offer the guest rings that do
    // not exist.
    let steps = Steps::default();
    let link = TestLink::new(&steps).failing(&[Op::SetPairs]);

    let built = VirtioViona::with_link(
        Arc::new(link),
        TEST_MAC,
        VIRTIO_NET_F_MAC,
        PAIRS,
        RingGate::new(),
    );

    assert!(built.is_err());
}

#[test]
fn more_pairs_are_offered_with_the_control_queue_and_the_count() {
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps));

    let offered = device.device_features();
    assert_ne!(offered & u64::from(VIRTIO_NET_F_MQ), 0);
    assert_ne!(offered & u64::from(VIRTIO_NET_F_CTRL_VQ), 0);
    // max_virtqueue_pairs follows the MAC and the status.
    assert_eq!(device.config_size(), 10);
    assert_eq!(VirtioDevice::cfg_read(&device, 8, 2), u32::from(PAIRS));
}

#[test]
fn the_driver_puts_more_pairs_in_use() {
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), MQ);

    let (ack, used, raise) = command(&device, CTRL, &pairs_set(3));

    assert_eq!(steps_of(&steps), [Step::SetUsePairs(3)]);
    assert_eq!(ack, OK);
    assert_eq!(used, 1, "the driver waits on the used ring for its answer");
    assert!(raise);
}

#[test]
fn a_count_already_in_use_is_not_sent_again() {
    // The driver can repeat the command as fast as it can kick.
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), MQ);

    command(&device, CTRL, &pairs_set(3));
    let (ack, ..) = command(&device, CTRL, &pairs_set(3));

    assert_eq!(steps_of(&steps), [Step::SetUsePairs(3)]);
    assert_eq!(ack, OK);
}

#[test]
fn a_count_the_device_did_not_offer_is_refused() {
    // The kernel indexes its rings by this count.
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), MQ);

    for pairs in [0, PAIRS + 1, u16::MAX] {
        let (ack, used, _) = command(&device, CTRL, &pairs_set(pairs));
        assert_eq!(ack, ERR, "{pairs} pairs");
        assert_eq!(used, 1, "a refused command is still answered");
    }

    assert_eq!(steps_of(&steps), []);
}

#[test]
fn any_other_command_is_refused() {
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), MQ);

    for request in [
        // Another class, another command of this class, a count cut
        // short, and no command at all.
        &[0u8, PAIRS_SET, 2, 0][..],
        &[CLASS_MQ, 1, 2, 0],
        &[CLASS_MQ, PAIRS_SET, 2],
        &[],
    ] {
        let (ack, ..) = command(&device, CTRL, request);
        assert_eq!(ack, ERR, "{request:?}");
    }

    assert_eq!(steps_of(&steps), []);
}

#[test]
fn a_driver_that_did_not_accept_more_pairs_cannot_use_them() {
    // Without `MQ` the driver programmed the first pair only, so
    // frames spread over more would land on rings with no buffers.
    // Its control queue is the queue after that pair.
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), CTRL_ONLY);

    let (ack, used, _) = command(&device, 2, &pairs_set(2));

    assert_eq!(ack, ERR);
    assert_eq!(used, 1);
    assert_eq!(steps_of(&steps), []);
}

#[test]
fn a_count_the_kernel_refuses_is_answered_with_an_error() {
    let steps = Steps::default();
    let link = TestLink::new(&steps).failing(&[Op::SetUsePairs]);
    let device = driven(&steps, link, MQ);

    let (ack, ..) = command(&device, CTRL, &pairs_set(2));

    assert_eq!(ack, ERR);
    // The poll thread goes on asking about the rings the kernel
    // still answers for.
    let inner = device.inner.lock().expect("viona lock");
    assert_eq!(*inner.use_pairs.lock().expect("pairs lock"), 1);
}

#[test]
fn a_command_with_nowhere_to_put_the_answer_is_dropped() {
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), MQ);
    let physmap = guest_with(&pairs_set(3));
    // The chain ends at the request.
    physmap
        .lookup(DESC, 16)
        .expect("mapped descriptor")
        .write(&VirtqDesc {
            addr: REQUEST,
            len: 4,
            flags: 0,
            next: 0,
        })
        .expect("write descriptor");
    let mut queues: Vec<VirtQueue> =
        (0..=CTRL).map(|_| VirtQueue::new(CTRL_SIZE)).collect();
    queues[usize::from(CTRL)].set_addr_modern(DESC, AVAIL, USED);

    VirtioDevice::notify_queue(&device, CTRL, &mut queues, &physmap);

    assert_eq!(steps_of(&steps), []);
}

#[test]
fn the_control_queue_is_never_a_kernel_ring() {
    // The kernel has no ring for it. A program or a kick sent down
    // for it names a ring that does not exist, or with one pair in
    // use the receive ring of the second.
    for (features, ctrl) in [(MQ, CTRL), (CTRL_ONLY, 2)] {
        let steps = Steps::default();
        let device = driven(&steps, TestLink::new(&steps), features);

        VirtioDevice::queue_addr_set(&device, ctrl, &addressed_queue());
        VirtioDevice::queue_intr_route(&device, ctrl, Some((0xFEE0_1000, 1)));

        assert_eq!(steps_of(&steps), [], "control queue {ctrl}");
        assert_eq!(VirtioDevice::kernel_ring_indices(&device, ctrl), Ok(None));
        assert_eq!(
            VirtioDevice::restore_ring_state(
                &device,
                ctrl,
                NET_QUEUE_SIZE,
                0x1_0000,
                0x2_0000,
                0x3_0000,
                0,
                0,
                0,
                0,
            ),
            Ok(()),
        );
        assert_eq!(steps_of(&steps), [], "control queue {ctrl}");
    }
}

/// A driver that programs queue 2 and only then accepts the control
/// queue without `MQ` has turned a kernel ring into its control queue.
/// No later write retires that ring, because a control queue address
/// is not sent to the kernel, so it is retired when the features land.
#[test]
fn a_kernel_ring_that_becomes_the_control_queue_is_retired() {
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps));
    VirtioDevice::queue_addr_set(&device, 2, &addressed_queue());
    VirtioDevice::queue_addr_set(&device, 3, &addressed_queue());
    steps.lock().expect("steps lock").clear();

    VirtioDevice::set_features(&device, CTRL_ONLY);

    assert_eq!(
        steps_of(&steps),
        [Step::SetFeatures(CTRL_ONLY), Step::RingReset(2)],
        "ring 3 is still a ring, and stays",
    );
    let inner = device.inner.lock().expect("viona lock");
    assert_eq!(inner.ring_state[2], RingState::Init);
    assert_eq!(inner.ring_state[3], RingState::Ready);
}

#[test]
fn a_driver_that_accepts_its_features_first_has_no_ring_retired() {
    // A reset the kernel was not asked for by the driver is a wait in
    // the kernel on every boot.
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps));
    steps.lock().expect("steps lock").clear();

    VirtioDevice::set_features(&device, CTRL_ONLY);

    assert_eq!(steps_of(&steps), [Step::SetFeatures(CTRL_ONLY)]);
}

#[test]
fn a_control_queue_ring_the_kernel_keeps_takes_the_link_with_it() {
    // The guest may free those pages as soon as the write returns.
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps).failing(&[Op::RingReset]));
    VirtioDevice::queue_addr_set(&device, 2, &addressed_queue());

    VirtioDevice::set_features(&device, CTRL_ONLY);

    assert!(steps_of(&steps).contains(&Step::Delete));
    assert!(device.inner.lock().expect("viona lock").halted);
}

/// A ring out of use still sets its pending flag when it finishes
/// work, and the kernel signals only when that flag goes from clear to
/// set. Left set, it keeps the ring from ever waking the poll thread
/// once the driver puts the pair back in use.
#[test]
fn a_pair_coming_into_use_has_its_pending_interrupts_delivered() {
    let steps = Steps::default();
    // Ring 1 is in use throughout, so it is the poll thread's.
    let link = Arc::new(TestLink::new(&steps).pending(1).pending(5));
    let device = VirtioViona::with_link(
        Arc::clone(&link) as Arc<dyn viona_api::LinkOps>,
        TEST_MAC,
        VIRTIO_NET_F_MAC,
        PAIRS,
        RingGate::new(),
    )
    .expect("a fresh device joins the gate");
    VirtioDevice::set_features(&device, MQ);
    steps.lock().expect("steps lock").clear();
    let raised = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&raised);
    device.install_interrupt(BackendIntr::detached(move |_session, ring| {
        sink.lock().expect("raised lock").push(ring);
    }));

    command(&device, CTRL, &pairs_set(3));

    assert_eq!(
        steps_of(&steps),
        [Step::SetUsePairs(3), Step::RingIntrClr(5)],
    );
    assert_eq!(*raised.lock().expect("raised lock"), [5]);

    // Going down brings no ring into use.
    steps.lock().expect("steps lock").clear();
    command(&device, CTRL, &pairs_set(1));
    assert_eq!(steps_of(&steps), [Step::SetUsePairs(1)]);
    assert_eq!(*raised.lock().expect("raised lock"), [5]);
    assert_eq!(*link.polled.lock().expect("polled lock"), [6]);
}

#[test]
fn a_ring_of_a_later_pair_is_programmed_routed_and_kicked() {
    let steps = Steps::default();
    let device = driven(&steps, TestLink::new(&steps), MQ);
    let ring = RINGS - 1;

    VirtioDevice::queue_intr_route(&device, ring, Some((0xFEE0_1000, 0x41)));
    VirtioDevice::queue_addr_set(&device, ring, &addressed_queue());
    let mut queues: Vec<VirtQueue> =
        (0..=CTRL).map(|_| VirtQueue::new(NET_QUEUE_SIZE)).collect();
    VirtioDevice::notify_queue(&device, ring, &mut queues, &PhysMap::new());

    let steps = steps_of(&steps);
    assert!(matches!(steps[0], Step::RingInit { ring: r, .. } if r == ring));
    assert_eq!(
        steps[1..],
        [
            Step::RingSetMsi {
                ring,
                addr: 0xFEE0_1000,
                msg: 0x41,
            },
            Step::RingKick(ring),
        ],
    );
}

#[test]
fn a_reset_stops_every_ring_and_goes_back_to_one_pair() {
    // The next driver starts on one pair. A kernel left on three
    // spreads its frames over rings it has not programmed.
    let steps = Steps::default();
    let device = running(&steps, TestLink::new(&steps));
    command(&device, CTRL, &pairs_set(3));
    steps.lock().expect("steps lock").clear();

    VirtioDevice::reset(&device);

    let steps = steps_of(&steps);
    assert!(steps.contains(&Step::SetUsePairs(1)));
    let reset: Vec<Step> = (0..RINGS).map(Step::RingReset).collect();
    assert_eq!(
        steps
            .iter()
            .copied()
            .filter(|s| matches!(s, Step::RingReset(_)))
            .collect::<Vec<_>>(),
        reset,
    );
}

#[test]
fn the_gate_stops_the_rings_of_every_pair() {
    // The gate's proof is that no worker is alive. A ring of a later
    // pair left running renews its lease under the write lock the
    // proof is used to take.
    let steps = Steps::default();
    let device = running(&steps, TestLink::new(&steps).live_rings(256));

    device.rings.run(|_| ()).expect("every ring stops");

    let paused: Vec<u16> = steps_of(&steps)
        .iter()
        .filter_map(|s| match s {
            Step::RingPause(ring) => Some(*ring),
            _ => None,
        })
        .collect();
    assert_eq!(paused, (0..RINGS).collect::<Vec<_>>());
}

#[test]
fn a_halt_resets_the_rings_of_every_pair() {
    let steps = Steps::default();
    let device = running(&steps, TestLink::new(&steps));

    device.halt();

    let reset: Vec<u16> = steps_of(&steps)
        .iter()
        .filter_map(|s| match s {
            Step::RingReset(ring) => Some(*ring),
            _ => None,
        })
        .collect();
    assert_eq!(reset, (0..RINGS).collect::<Vec<_>>());
}

#[test]
fn the_poll_asks_about_the_rings_of_the_pairs_in_use() {
    // The kernel refuses a count above the rings in use and signals
    // for no ring past them. A poll that asked about two rings after
    // the driver put three pairs in use would never clear ring 5,
    // and the wait would return at once for ever.
    let steps = Steps::default();
    let link = Arc::new(TestLink::new(&steps).pending(5));
    let device = VirtioViona::with_link(
        Arc::clone(&link) as Arc<dyn viona_api::LinkOps>,
        TEST_MAC,
        VIRTIO_NET_F_MAC,
        PAIRS,
        RingGate::new(),
    )
    .expect("a fresh device joins the gate");
    VirtioDevice::set_features(&device, MQ);
    let use_pairs =
        Arc::clone(&device.inner.lock().expect("viona lock").use_pairs);
    let (slot, raised) = wired_interrupt();

    deliver_pending(link.as_ref(), &slot, &use_pairs, &null_log());
    assert!(cleared(&steps).is_empty(), "ring 5 is not in use yet");

    command(&device, CTRL, &pairs_set(3));
    deliver_pending(link.as_ref(), &slot, &use_pairs, &null_log());

    // The command looks at the rings it brought into use, which is
    // the second poll and the first clear. This link reports ring 5
    // pending every time, so the poll thread finds it again.
    assert_eq!(*link.polled.lock().expect("polled lock"), [2, 6, 6]);
    assert_eq!(cleared(&steps), [5, 5]);
    assert_eq!(*raised.lock().expect("raised lock"), [5]);
}

#[test]
fn the_pairs_in_use_move_with_a_migration() {
    // Nothing in the rings or the features records them.
    let steps = Steps::default();
    let source = driven(&steps, TestLink::new(&steps), MQ);
    command(&source, CTRL, &pairs_set(3));

    let state =
        VirtioDevice::export_device_state(&source).expect("the device exports");
    assert_eq!(
        state,
        Some(VirtioDeviceMigrateState::Net(NetMigrateState {
            use_pairs: 3
        })),
    );

    let there = Steps::default();
    let dest = mq_device(TestLink::new(&there));
    there.lock().expect("steps lock").clear();
    VirtioDevice::restore_device_state(&dest, state.as_ref(), &PhysMap::new())
        .expect("the device takes its own state");

    assert_eq!(steps_of(&there), [Step::SetUsePairs(3)]);
}

/// The guest path refuses the command without `MQ`. A payload that
/// claims the result without the feature would leave the kernel
/// steering packets to rings the driver cannot bring into use.
#[test]
fn pairs_in_use_without_mq_in_the_payload_are_refused() {
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps));
    let pairs = |use_pairs| {
        Some(VirtioDeviceMigrateState::Net(NetMigrateState { use_pairs }))
    };
    let check = |state: Option<VirtioDeviceMigrateState>, features| {
        VirtioDevice::check_device_state(&device, state.as_ref(), features)
    };

    assert!(check(pairs(3), CTRL_ONLY).is_err());
    assert!(check(pairs(2), 0).is_err());
    check(pairs(3), MQ).expect("a multiqueue driver set three pairs");
    check(pairs(1), CTRL_ONLY).expect("one pair needs no feature");
    check(None, 0).expect("a one-pair source sends no state");
}

#[test]
fn a_payload_with_pairs_the_device_does_not_have_is_refused() {
    let steps = Steps::default();
    let device = mq_device(TestLink::new(&steps));
    steps.lock().expect("steps lock").clear();
    let physmap = PhysMap::new();

    for use_pairs in [0, PAIRS + 1] {
        let state =
            VirtioDeviceMigrateState::Net(NetMigrateState { use_pairs });
        assert!(VirtioDevice::restore_device_state(
            &device,
            Some(&state),
            &physmap
        )
        .is_err());
    }
    let other = VirtioDeviceMigrateState::Vsock(VsockMigrateState {
        next_host_port: 1,
    });
    assert!(VirtioDevice::restore_device_state(
        &device,
        Some(&other),
        &physmap
    )
    .is_err());
    // A one-pair source sends no state, and one pair is where the
    // device already is.
    VirtioDevice::restore_device_state(&device, None, &physmap)
        .expect("no state is one pair");

    assert_eq!(steps_of(&steps), []);
}
