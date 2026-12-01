// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Migration message codec over WebSocket binary frames.
//!
//! Structured data is RON text. Memory pages are raw binary.
//!
//! # Wire format
//!
//! Each WebSocket binary frame is `[payload...][tag: u8]`. The tag is
//! the last byte and identifies the [`MessageType`]. The frame length
//! gives the payload length, so there is no length prefix. All integers
//! are little-endian.

use serde::{Deserialize, Serialize};

use crate::limits;

/// Message types in the migration protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    /// Acknowledgement. Empty payload.
    Okay = 0,
    /// Failure. Payload: a RON-serialized [`MigrateError`].
    Error = 1,
    /// Payload: RON-serialized structured data.
    Serialized = 2,
    /// Payload: a RON list of the GPAs of the next PageBatch. Sent
    /// only when those pages are not contiguous.
    MemFetch = 7,
    /// End of a memory transfer phase. Empty payload.
    MemEnd = 9,
    /// Acknowledges the end of memory transfer. Empty payload.
    MemDone = 10,
    /// Batch of memory pages.
    ///
    /// Payload: `[base_gpa: u64][page_count: u32][flags: u32][data...]`.
    /// Flags bit 0 ([`PAGE_BATCH_FLAG_ZSTD`]): `data` is zstd-compressed.
    PageBatch = 11,
    /// The source paused the VM. The next RAM pass is the final one.
    /// Empty payload.
    PauseSignal = 12,
}

/// PageBatch flag: data payload is zstd-compressed.
pub const PAGE_BATCH_FLAG_ZSTD: u32 = 1 << 0;

impl MessageType {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Okay),
            1 => Some(Self::Error),
            2 => Some(Self::Serialized),
            7 => Some(Self::MemFetch),
            9 => Some(Self::MemEnd),
            10 => Some(Self::MemDone),
            11 => Some(Self::PageBatch),
            12 => Some(Self::PauseSignal),
            _ => None,
        }
    }
}

/// Errors that can occur during migration.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
pub enum MigrateError {
    #[error("protocol negotiation failed: {0}")]
    ProtocolMismatch(String),
    #[error("preamble mismatch: {0}")]
    PreambleMismatch(String),
    #[error("unexpected message: expected {expected}, got {got}")]
    UnexpectedMessage { expected: String, got: String },
    #[error("codec error: {0}")]
    Codec(String),
    #[error("websocket error: {0}")]
    WebSocket(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("vmm-data error: {0}")]
    VmmData(String),
    #[error("state import/export error: {0}")]
    State(String),
    #[error("remote error: {0}")]
    RemoteError(String),
    #[error("phase error: {0}")]
    Phase(String),
    /// The source handed the guest over and then lost the peer.
    ///
    /// The source cannot take the guest back, because the destination
    /// may run it. The VM stays paused until an operator decides.
    #[error("handed over but unconfirmed: {0}")]
    Committed(String),
}

impl From<std::io::Error> for MigrateError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl From<vmm_vmstate::StateError> for MigrateError {
    fn from(e: vmm_vmstate::StateError) -> Self {
        match e {
            vmm_vmstate::StateError::VmmData(why) => Self::VmmData(why),
            vmm_vmstate::StateError::State(why) => Self::State(why),
        }
    }
}

impl From<tungstenite::Error> for MigrateError {
    fn from(e: tungstenite::Error) -> Self {
        Self::WebSocket(e.to_string())
    }
}

impl From<ron::Error> for MigrateError {
    fn from(e: ron::Error) -> Self {
        Self::Codec(format!("RON deserialize: {e}"))
    }
}

impl From<ron::error::SpannedError> for MigrateError {
    fn from(e: ron::error::SpannedError) -> Self {
        Self::Codec(format!("RON deserialize: {e}"))
    }
}

/// Aggregated device state for a single Serialized message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceState {
    /// Per-vCPU state payloads, indexed by vCPU ID.
    pub vcpus: Vec<VcpuStatePayload>,
    /// System device state payloads (IOAPIC, ATPIT, etc.).
    pub devices: Vec<DevicePayload>,
    /// Emulated-device state, keyed by the device's PCI address on the
    /// source. The destination restores by that address alone.
    pub emulated: Vec<DeviceStatePayload>,
    /// Hyper-V enlightenment state, if the VM has it. It is not a PCI
    /// device, so it is not in `emulated`.
    pub hyperv: Option<HypervMigrateState>,
    /// Devices with no PCI address, each under its registry id. Empty
    /// from a v8 or older source.
    #[serde(default)]
    pub platform: Vec<PlatformStatePayload>,
}

/// The kernel's share of the state is `vmm_vmstate`'s, which the
/// firehyve snapshot stores too.
pub use vmm_vmstate::cpu::CpuFeatures;
pub use vmm_vmstate::{DevicePayload, TimeData, VcpuStatePayload};

/// The device state types are the device crate's own, so a device
/// exports what the wire carries with nothing copied in between.
pub use vmm_devices::lifecycle::{
    DeviceMigrateState, DeviceStatePayload, HypervMigrateState,
    MigratePciState, PlatformIdentity, PlatformStatePayload, WireBdf,
};

/// High-level migration protocol message.
///
/// Each variant has one [`MessageType`] tag. [`Message::encode`] and
/// [`Message::decode`] convert to and from WebSocket binary frames.
#[derive(Debug, Clone)]
pub enum Message {
    Okay,
    Error(MigrateError),
    /// RON text: protocol offer, preamble, time data or device state.
    Serialized(Vec<u8>),
    /// The GPAs of the next PageBatch. Sent only when the batch's pages
    /// are not contiguous.
    MemFetch(Vec<u64>),
    MemEnd,
    MemDone,
    PageBatch {
        /// GPA of the first page. Ignored when a MemFetch precedes the
        /// batch.
        base_gpa: u64,
        /// Number of 4 KiB pages, 1 to
        /// [`limits::MAX_PAGES_PER_BATCH`].
        page_count: u32,
        /// Bit 0 ([`PAGE_BATCH_FLAG_ZSTD`]): `data` is zstd-compressed.
        /// All other bits must be zero.
        flags: u32,
        data: Vec<u8>,
    },
    PauseSignal,
}

impl Message {
    /// The variant name, for an error about an unexpected message.
    ///
    /// It never includes the payload: a peer must not control log text.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Okay => "Okay",
            Self::Error(_) => "Error",
            Self::Serialized(_) => "Serialized",
            Self::MemFetch(_) => "MemFetch",
            Self::MemEnd => "MemEnd",
            Self::MemDone => "MemDone",
            Self::PageBatch { .. } => "PageBatch",
            Self::PauseSignal => "PauseSignal",
        }
    }

    /// Encode this message as `[payload...][tag: u8]`.
    pub fn encode(&self) -> tungstenite::Message {
        let (tag, payload) = match self {
            Message::Okay => (MessageType::Okay, Vec::new()),
            Message::Error(e) => {
                let data = ron::ser::to_string(e)
                    .unwrap_or_else(|_| "serialization_failed".to_string());
                (MessageType::Error, data.into_bytes())
            }
            Message::Serialized(data) => {
                (MessageType::Serialized, data.clone())
            }
            Message::MemFetch(gpas) => {
                let data = ron::ser::to_string(gpas)
                    .unwrap_or_else(|_| "[]".to_string());
                (MessageType::MemFetch, data.into_bytes())
            }
            Message::MemEnd => (MessageType::MemEnd, Vec::new()),
            Message::MemDone => (MessageType::MemDone, Vec::new()),
            Message::PageBatch {
                base_gpa,
                page_count,
                flags,
                ref data,
            } => {
                let mut payload = Vec::with_capacity(16 + data.len());
                payload.extend_from_slice(&base_gpa.to_le_bytes());
                payload.extend_from_slice(&page_count.to_le_bytes());
                payload.extend_from_slice(&flags.to_le_bytes());
                payload.extend_from_slice(data);
                (MessageType::PageBatch, payload)
            }
            Message::PauseSignal => (MessageType::PauseSignal, Vec::new()),
        };

        let mut frame = payload;
        frame.push(tag as u8);
        tungstenite::Message::Binary(frame)
    }

    /// Decode a WebSocket binary frame into a Message.
    pub fn decode(ws_msg: tungstenite::Message) -> Result<Self, MigrateError> {
        let data = match ws_msg {
            tungstenite::Message::Binary(d) => d,
            tungstenite::Message::Close(_) => {
                return Err(MigrateError::WebSocket(
                    "connection closed".to_string(),
                ));
            }
            other => {
                return Err(MigrateError::Codec(format!(
                    "expected binary frame, got {:?}",
                    other,
                )));
            }
        };

        if data.is_empty() {
            return Err(MigrateError::Codec(
                "empty frame (no tag byte)".to_string(),
            ));
        }

        let tag_byte = data[data.len() - 1];
        let payload = &data[..data.len() - 1];

        let tag = MessageType::from_u8(tag_byte).ok_or_else(|| {
            MigrateError::Codec(format!("unknown message tag: {tag_byte}"))
        })?;

        match tag {
            MessageType::Okay => Ok(Message::Okay),
            MessageType::Error => {
                let err: MigrateError =
                    ron::from_str(Self::text(payload, "Error")?)?;
                Ok(Message::Error(err))
            }
            MessageType::Serialized => {
                Ok(Message::Serialized(payload.to_vec()))
            }
            MessageType::MemFetch => {
                let gpas: Vec<u64> =
                    ron::from_str(Self::text(payload, "MemFetch")?)?;
                if gpas.len() > limits::MAX_SPARSE_GPAS {
                    return Err(MigrateError::Codec(format!(
                        "MemFetch has too many GPAs: {}",
                        gpas.len(),
                    )));
                }
                Ok(Message::MemFetch(gpas))
            }
            MessageType::MemEnd => Ok(Message::MemEnd),
            MessageType::MemDone => Ok(Message::MemDone),
            MessageType::PageBatch => {
                if payload.len() < 16 {
                    return Err(MigrateError::Codec(
                        "PageBatch too short for header".to_string(),
                    ));
                }
                let word = |at: usize| -> [u8; 4] {
                    payload[at..at + 4].try_into().expect("4 bytes")
                };
                let base_gpa = u64::from_le_bytes(
                    payload[..8].try_into().expect("8 bytes"),
                );
                let page_count = u32::from_le_bytes(word(8));
                let flags = u32::from_le_bytes(word(12));
                if page_count == 0 || page_count > limits::MAX_PAGES_PER_BATCH {
                    return Err(MigrateError::Codec(format!(
                        "invalid PageBatch page count: {page_count}",
                    )));
                }
                if flags & !PAGE_BATCH_FLAG_ZSTD != 0 {
                    return Err(MigrateError::Codec(format!(
                        "unknown PageBatch flags: {flags:#x}",
                    )));
                }
                Ok(Message::PageBatch {
                    base_gpa,
                    page_count,
                    flags,
                    data: payload[16..].to_vec(),
                })
            }
            MessageType::PauseSignal => Ok(Message::PauseSignal),
        }
    }

    /// Encode a serializable value as a Serialized message.
    pub fn serialized<T: Serialize>(val: &T) -> Result<Self, MigrateError> {
        let data = ron::ser::to_string(val)
            .map_err(|e| MigrateError::Codec(format!("RON serialize: {e}")))?;
        Ok(Message::Serialized(data.into_bytes()))
    }

    /// The payload as text, for the RON decoders.
    fn text<'a>(
        payload: &'a [u8],
        what: &str,
    ) -> Result<&'a str, MigrateError> {
        std::str::from_utf8(payload).map_err(|e| {
            MigrateError::Codec(format!("invalid UTF-8 in {what}: {e}"))
        })
    }

    /// Decode the payload of a Serialized message.
    pub fn deserialize<T: for<'de> Deserialize<'de>>(
        data: &[u8],
    ) -> Result<T, MigrateError> {
        let val: T = ron::from_str(Self::text(data, "Serialized")?)?;
        Ok(val)
    }
}

/// Protocol negotiation offer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolOffer {
    /// Supported protocol strings, such as
    /// [`crate::protocol::PROTOCOL_RON`].
    pub protocols: Vec<String>,
}

/// Protocol negotiation selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolSelect {
    pub protocol: String,
}

/// One device of the source, as listed in the preamble.
///
/// The destination compares this set with its own before it accepts a
/// page. A destination with a missing disk fails the migration instead
/// of resuming a guest with a dead disk.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct DeviceIdentity {
    pub bdf: WireBdf,
    /// The device's `type_name()`. Two devices of different kinds at
    /// one address do not match.
    pub kind: String,
}

impl std::fmt::Display for DeviceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.kind, self.bdf)
    }
}

/// Preamble exchanged during the Sync phase.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationPreamble {
    pub num_cpus: u32,
    pub mem_size: u64,
    /// Every device that carries migration state, sorted by address.
    pub devices: Vec<DeviceIdentity>,
    /// Every device with no PCI address that carries state, sorted by
    /// id. Empty from a v8 or older source.
    #[serde(default)]
    pub platform: Vec<PlatformIdentity>,
    /// CPU feature bits from the source host for compatibility check.
    /// The destination rejects migration if it lacks any of these features.
    pub cpu_features: Option<CpuFeatures>,
    /// The source host's XSAVE area, which every vCPU's `fpu` follows.
    pub xsave: crate::xsave::XsaveLayout,
    /// The source host's wall clock when it sent this, in ns since the
    /// epoch. `None` from a v9 or older source. See [`crate::clock`].
    #[serde(default)]
    pub wall_clock_ns: Option<u64>,
    /// Whether the guest has the Hyper-V enlightenment. `None` from an
    /// older source, which the device state then answers late.
    #[serde(default)]
    pub hyperv: Option<bool>,
    /// Whether the source carries AMD PMU state, which only an AMD host
    /// can take. `None` from an older source.
    #[serde(default)]
    pub pmu_amd: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(msg: &Message) -> Message {
        let ws_msg = msg.encode();
        Message::decode(ws_msg).expect("decode should succeed")
    }

    #[test]
    fn roundtrip_okay() {
        let out = roundtrip(&Message::Okay);
        assert!(matches!(out, Message::Okay));
    }

    #[test]
    fn roundtrip_mem_end() {
        let out = roundtrip(&Message::MemEnd);
        assert!(matches!(out, Message::MemEnd));
    }

    #[test]
    fn roundtrip_mem_done() {
        let out = roundtrip(&Message::MemDone);
        assert!(matches!(out, Message::MemDone));
    }

    #[test]
    fn roundtrip_error() {
        let err = MigrateError::ProtocolMismatch("test error".to_string());
        let out = roundtrip(&Message::Error(err));
        match out {
            Message::Error(MigrateError::ProtocolMismatch(s)) => {
                assert_eq!(s, "test error");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn roundtrip_serialized() {
        let offer = ProtocolOffer {
            protocols: vec![crate::protocol::PROTOCOL_RON.to_string()],
        };
        let msg = Message::serialized(&offer).unwrap();
        let out = roundtrip(&msg);
        match out {
            Message::Serialized(data) => {
                let decoded: ProtocolOffer =
                    Message::deserialize(&data).unwrap();
                assert_eq!(decoded.protocols, offer.protocols);
            }
            other => panic!("expected Serialized, got {other:?}"),
        }
    }

    #[test]
    fn roundtrip_mem_fetch() {
        let gpas = vec![0x1000u64, 0x2000, 0x5000];
        let out = roundtrip(&Message::MemFetch(gpas.clone()));
        match out {
            Message::MemFetch(g) => assert_eq!(g, gpas),
            other => panic!("expected MemFetch, got {other:?}"),
        }
    }

    #[test]
    fn decode_mem_fetch_rejects_too_many_gpas() {
        let msg = Message::MemFetch(vec![0; limits::MAX_SPARSE_GPAS + 1]);
        assert!(Message::decode(msg.encode()).is_err());
    }

    #[test]
    fn decode_empty_frame_fails() {
        let ws = tungstenite::Message::Binary(Vec::new());
        let result = Message::decode(ws);
        assert!(result.is_err());
    }

    #[test]
    fn roundtrip_page_batch() {
        let data = vec![0xABu8; 4096 * 4]; // 4 pages
        let msg = Message::PageBatch {
            base_gpa: 0x10_0000,
            page_count: 4,
            flags: PAGE_BATCH_FLAG_ZSTD,
            data: data.clone(),
        };
        let out = roundtrip(&msg);
        match out {
            Message::PageBatch {
                base_gpa,
                page_count,
                flags,
                data: d,
            } => {
                assert_eq!(base_gpa, 0x10_0000);
                assert_eq!(page_count, 4);
                assert_eq!(flags, PAGE_BATCH_FLAG_ZSTD);
                assert_eq!(d, data);
            }
            other => panic!("expected PageBatch, got {other:?}"),
        }
    }

    #[test]
    fn decode_page_batch_rejects_out_of_range_page_count() {
        let msg = Message::PageBatch {
            base_gpa: 0,
            page_count: limits::MAX_PAGES_PER_BATCH + 1,
            flags: 0,
            data: Vec::new(),
        };
        assert!(Message::decode(msg.encode()).is_err());
    }

    #[test]
    fn decode_page_batch_rejects_unknown_flags() {
        let msg = Message::PageBatch {
            base_gpa: 0,
            page_count: 1,
            flags: 1 << 1,
            data: vec![0; 4096],
        };
        assert!(Message::decode(msg.encode()).is_err());
    }

    #[test]
    fn roundtrip_pause_signal() {
        let out = roundtrip(&Message::PauseSignal);
        assert!(matches!(out, Message::PauseSignal));
    }

    #[test]
    fn decode_unknown_tag_fails() {
        let ws = tungstenite::Message::Binary(vec![0xFF]);
        let result = Message::decode(ws);
        assert!(result.is_err());
    }

    #[test]
    fn roundtrip_preamble_keeps_device_identity() {
        let devices = vec![DeviceIdentity {
            bdf: WireBdf {
                bus: 0,
                dev: 5,
                func: 0,
            },
            kind: "virtio-blk".to_string(),
        }];
        let platform = vec![PlatformIdentity {
            id: "lpc/com2".to_string(),
            kind: "lpc-uart".to_string(),
        }];
        let preamble = MigrationPreamble {
            num_cpus: 4,
            mem_size: 1024 * 1024 * 1024,
            devices: devices.clone(),
            platform: platform.clone(),
            cpu_features: None,
            xsave: crate::xsave::XsaveLayout {
                size: 576,
                components: Vec::new(),
            },
            wall_clock_ns: Some(1_700_000_000_000_000_000),
            hyperv: Some(true),
            pmu_amd: Some(false),
        };
        let msg = Message::serialized(&preamble).unwrap();
        match roundtrip(&msg) {
            Message::Serialized(data) => {
                let decoded: MigrationPreamble =
                    Message::deserialize(&data).unwrap();
                assert_eq!(decoded.num_cpus, 4);
                assert_eq!(decoded.mem_size, 1024 * 1024 * 1024);
                assert_eq!(decoded.devices, devices);
                assert_eq!(decoded.platform, platform);
                assert_eq!(
                    decoded.wall_clock_ns,
                    Some(1_700_000_000_000_000_000)
                );
            }
            other => panic!("expected Serialized, got {other:?}"),
        }
    }

    #[test]
    fn a_preamble_without_an_xsave_layout_is_refused() {
        // What a v4 source sends: the destination cannot place the
        // guest's FPU state without the source's layout (OSF-2).
        let v4 = "(num_cpus:1,mem_size:4096,devices:[],cpu_features:None)";
        Message::deserialize::<MigrationPreamble>(v4.as_bytes())
            .expect_err("no xsave layout");
    }

    #[test]
    fn a_retired_message_tag_is_refused() {
        // Tags 3, 4, 5, 6 and 8 are retired. No decoder exists for
        // them, and a peer must not reach one.
        for tag in [3u8, 4, 5, 6, 8] {
            let frame = tungstenite::Message::Binary(vec![0, tag]);
            assert!(
                Message::decode(frame).is_err(),
                "tag {tag} must not decode"
            );
        }
    }

    #[test]
    fn an_unexpected_message_is_named_by_variant_not_by_payload() {
        // A peer must not choose what goes in a log line.
        let msg = Message::Serialized(b"\n\x1b[2J".to_vec());
        assert_eq!(msg.name(), "Serialized");
    }

    #[test]
    fn device_state_carries_one_payload_per_address() {
        use vmm_devices::lifecycle::{DeviceStatePayload, VirtioMigrateState};
        let state = DeviceState {
            vcpus: Vec::new(),
            devices: Vec::new(),
            hyperv: None,
            emulated: vec![
                DeviceStatePayload {
                    bdf: WireBdf {
                        bus: 0,
                        dev: 4,
                        func: 0,
                    },
                    state: Some(DeviceMigrateState::Virtio(
                        VirtioMigrateState::default(),
                    )),
                },
                DeviceStatePayload {
                    bdf: WireBdf {
                        bus: 0,
                        dev: 5,
                        func: 0,
                    },
                    state: Some(DeviceMigrateState::Virtio(
                        VirtioMigrateState::default(),
                    )),
                },
            ],
            platform: vec![PlatformStatePayload {
                id: "lpc/com1".to_string(),
                state: DeviceMigrateState::Uart(
                    vmm_devices::lifecycle::UartMigrateState {
                        ier: 0x02,
                        tx: b"login: ".to_vec(),
                        ..Default::default()
                    },
                ),
            }],
        };
        let msg = Message::serialized(&state).unwrap();
        match roundtrip(&msg) {
            Message::Serialized(data) => {
                let decoded: DeviceState = Message::deserialize(&data).unwrap();
                let addrs: Vec<String> = decoded
                    .emulated
                    .iter()
                    .map(|d| d.bdf.to_string())
                    .collect();
                assert_eq!(addrs, ["0.4.0", "0.5.0"]);
                assert_eq!(decoded.platform, state.platform);
            }
            other => panic!("expected Serialized, got {other:?}"),
        }
    }

    fn nvme_cq(
        held: Vec<vmm_devices::lifecycle::NvmeMigrateCqe>,
    ) -> DeviceStatePayload {
        use vmm_devices::lifecycle::{
            DeviceMigrateState, NvmeMigrateCq, NvmeMigrateState, WireBdf,
        };
        DeviceStatePayload {
            bdf: WireBdf {
                bus: 0,
                dev: 4,
                func: 0,
            },
            state: Some(DeviceMigrateState::Nvme(NvmeMigrateState {
                io_cqs: vec![Some(NvmeMigrateCq {
                    base: 0x4000,
                    size: 2,
                    head: 0,
                    tail: 1,
                    phase: true,
                    iv: 1,
                    ien: true,
                    held,
                })],
                ..Default::default()
            })),
        }
    }

    #[test]
    fn a_v2_nvme_payload_decodes_with_nothing_held() {
        let v4 = nvme_cq(Vec::new());
        let text = ron::ser::to_string(&v4).expect("encode");
        assert!(text.contains(",held:[]"), "{text}");
        assert!(text.contains(",namespace:None"), "{text}");
        assert!(text.contains(",backend:None"), "{text}");
        assert!(text.contains(",identity:None"), "{text}");
        let v2 = text
            .replace(",held:[]", "")
            .replace(",namespace:None", "")
            .replace(",backend:None", "")
            .replace(",identity:None", "");

        let decoded: DeviceStatePayload =
            Message::deserialize(v2.as_bytes()).expect("decode v2");
        assert_eq!(decoded, v4);
    }

    /// A virtio device that keeps nothing behind its rings sends what a
    /// v12 peer sends, and a v12 peer's payload decodes with no device
    /// state, so a VM without virtio-gpu or virtio-snd moves either way.
    #[test]
    fn a_virtio_payload_without_device_state_is_the_v12_payload() {
        use vmm_devices::lifecycle::VirtioMigrateState;
        let state = DeviceMigrateState::Virtio(VirtioMigrateState::default());
        let text = ron::ser::to_string(&state).expect("encode");
        assert!(!text.contains("device"), "{text}");

        let decoded: DeviceMigrateState =
            Message::deserialize(text.as_bytes()).expect("decode v12");
        assert_eq!(decoded, state);
    }

    /// The tablet's wheel state is new in v13. A v12 payload decodes
    /// with no steps pending, and a v12 peer, whose tablet has no wheel
    /// fields, reads a v13 payload and drops them.
    #[test]
    fn the_tablet_wheel_is_optional_on_the_wire() {
        use vmm_devices::lifecycle::XhciMigrateTablet;
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct V12Tablet {
            buttons: u8,
            x: u16,
            y: u16,
            report_pending: bool,
            address: u8,
            configuration: u8,
            idle_rate: u8,
        }
        let tablet = XhciMigrateTablet {
            buttons: 1,
            x: 0x100,
            y: 0x200,
            wheel: 2,
            wheel_buttons: 0x08,
            report_pending: true,
            address: 3,
            configuration: 1,
            idle_rate: 0,
        };
        let text = ron::ser::to_string(&tablet).expect("encode");
        let old: V12Tablet = ron::from_str(&text).expect("a v12 peer reads it");
        assert_eq!((old.x, old.y, old.address), (0x100, 0x200, 3));

        let v12 = text.replace(",wheel:2", "").replace(",wheel_buttons:8", "");
        assert!(!v12.contains("wheel"), "{v12}");
        let decoded: XhciMigrateTablet =
            ron::from_str(&v12).expect("a v12 payload decodes");
        assert_eq!(
            decoded,
            XhciMigrateTablet {
                wheel: 0,
                wheel_buttons: 0,
                ..tablet
            }
        );
    }

    /// The blob fields are optional on the wire: a GPU payload without
    /// them decodes as having no blobs.
    #[test]
    fn a_gpu_payload_without_blobs_decodes_with_none() {
        use vmm_devices::lifecycle::{
            DeviceMigrateState, GpuMigrateScanout, GpuMigrateState,
            VirtioDeviceMigrateState, VirtioMigrateState, WireBdf,
        };
        let now = DeviceStatePayload {
            bdf: WireBdf {
                bus: 0,
                dev: 7,
                func: 0,
            },
            state: Some(DeviceMigrateState::Virtio(VirtioMigrateState {
                device: Some(VirtioDeviceMigrateState::Gpu(GpuMigrateState {
                    scanout: Some(GpuMigrateScanout {
                        resource_id: 1,
                        width: 8,
                        height: 6,
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        };
        let text = ron::ser::to_string(&now).expect("encode");
        assert!(text.contains(",blob:None"), "{text}");
        assert!(text.contains(",blobs:[]"), "{text}");
        let before = text.replace(",blob:None", "").replace(",blobs:[]", "");

        let decoded: DeviceStatePayload =
            Message::deserialize(before.as_bytes()).expect("decode");
        assert_eq!(decoded, now);
    }

    fn with_backend(
        backend: vmm_devices::lifecycle::NvmeMigrateBackend,
    ) -> DeviceStatePayload {
        let mut payload = nvme_cq(Vec::new());
        if let Some(DeviceMigrateState::Nvme(state)) = payload.state.as_mut() {
            state.backend = Some(backend);
        }
        payload
    }

    #[test]
    fn an_nvme_store_survives_the_wire() {
        use vmm_devices::lifecycle::NvmeMigrateBackend;
        for backend in [
            NvmeMigrateBackend::File,
            NvmeMigrateBackend::MantaBlock {
                volume: "6f1c2a8e-0000-4000-8000-000000000001"
                    .parse()
                    .expect("a UUID"),
            },
        ] {
            let payload = with_backend(backend);
            let msg = Message::serialized(&payload).expect("encode");
            let Message::Serialized(data) = roundtrip(&msg) else {
                panic!("expected Serialized");
            };
            let decoded: DeviceStatePayload =
                Message::deserialize(&data).expect("decode");
            assert_eq!(decoded, payload);
        }
    }

    fn on_volume(volume: &str) -> String {
        let text = ron::ser::to_string(&with_backend(
            vmm_devices::lifecycle::NvmeMigrateBackend::File,
        ))
        .expect("encode");
        let named = text.replace(
            "backend:Some(File)",
            &format!("backend:Some(MantaBlock(volume:{volume:?}))"),
        );
        assert_ne!(named, text);
        named
    }

    #[test]
    fn a_volume_that_is_not_a_uuid_is_refused() {
        // The name reaches the destination's log in a refusal, so only
        // a UUID may get that far.
        for volume in ["", "vol-1", "6f1c2a8e\n\u{1b}[2J"] {
            Message::deserialize::<DeviceStatePayload>(
                on_volume(volume).as_bytes(),
            )
            .expect_err(volume);
        }
    }

    #[test]
    fn a_volume_is_the_same_in_either_case() {
        let lower: DeviceStatePayload = Message::deserialize(
            on_volume("6f1c2a8e-0000-4000-8000-00000000abcd").as_bytes(),
        )
        .expect("lower case");
        let upper: DeviceStatePayload = Message::deserialize(
            on_volume("6F1C2A8E-0000-4000-8000-00000000ABCD").as_bytes(),
        )
        .expect("upper case");
        assert_eq!(lower, upper);
    }

    #[test]
    fn an_unknown_nvme_store_is_refused() {
        let text = ron::ser::to_string(&with_backend(
            vmm_devices::lifecycle::NvmeMigrateBackend::File,
        ))
        .expect("encode");
        let unknown = text.replace("backend:Some(File)", "backend:Some(Nfs)");
        assert_ne!(unknown, text);

        Message::deserialize::<DeviceStatePayload>(unknown.as_bytes())
            .expect_err("a store this build does not know");
    }

    #[test]
    fn held_nvme_completions_survive_the_wire() {
        let held = vec![vmm_devices::lifecycle::NvmeMigrateCqe {
            sqid: 1,
            cid: 0x77,
            status: 0x4004,
            cdw0: 9,
        }];
        let payload = nvme_cq(held);
        let msg = Message::serialized(&payload).expect("encode");
        let Message::Serialized(data) = roundtrip(&msg) else {
            panic!("expected Serialized");
        };
        let decoded: DeviceStatePayload =
            Message::deserialize(&data).expect("decode");
        assert_eq!(decoded, payload);
    }
}
