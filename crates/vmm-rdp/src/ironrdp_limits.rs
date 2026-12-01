// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The bounds the vendored IronRDP crates add (see THIRD_PARTY.md). They
//! hold after login, when the bridge no longer limits what comes in.

use ironrdp_dvc::pdu::{
    CapabilitiesResponsePdu, CapsVersion, CreateResponsePdu, CreationStatus,
    DataFirstPdu, DataPdu, DrdynvcClientPdu, DrdynvcDataPdu,
};
use ironrdp_dvc::{
    DrdynvcServer, DvcMessage, DvcProcessor, DvcServerProcessor,
};
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::PduResult;
use ironrdp_svc::{StaticVirtualChannel, SvcMessage, SvcProcessor};

const MIB: usize = 1024 * 1024;

#[derive(Debug)]
struct Sink;

ironrdp_core::impl_as_any!(Sink);

impl SvcProcessor for Sink {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(b"sink\0\0\0\0")
    }

    fn process(&mut self, _: &[u8]) -> PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcProcessor for Sink {
    fn channel_name(&self) -> &str {
        "sink"
    }

    fn start(&mut self, _: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _: u32, _: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcServerProcessor for Sink {}

/// A static channel chunk: CHANNEL_PDU_HEADER, then the data.
fn chunk(total: usize, flags: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&u32::try_from(total).expect("u32").to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(data);
    out
}

const FLAG_FIRST: u32 = 0x1;
const FLAG_LAST: u32 = 0x2;

#[test]
fn static_channel_chunks_without_an_end_are_bounded() {
    let mut svc = StaticVirtualChannel::new(Sink);
    let data = vec![0u8; 64 * 1024];
    let mut refused = false;
    svc.process(&chunk(16 * MIB, FLAG_FIRST, &data))
        .expect("the first chunk");
    for _ in 0..(16 * MIB / data.len()) {
        if svc.process(&chunk(16 * MIB, 0, &data)).is_err() {
            refused = true;
            break;
        }
    }
    assert!(refused, "16 MiB of chunks were kept");

    // A message under the bound still goes through.
    svc.process(&chunk(4, FLAG_FIRST | FLAG_LAST, b"ping"))
        .expect("a whole message after the refusal");
}

fn dvc_open() -> DrdynvcServer {
    let mut server = DrdynvcServer::new().with_dynamic_channel(Sink);
    SvcProcessor::start(&mut server).expect("start");
    let caps = DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(
        CapsVersion::V1,
    ));
    SvcProcessor::process(&mut server, &encode(&caps)).expect("caps");
    let created =
        DrdynvcClientPdu::Create(CreateResponsePdu::new(0, CreationStatus::OK));
    SvcProcessor::process(&mut server, &encode(&created)).expect("created");
    server
}

fn encode(pdu: &DrdynvcClientPdu) -> Vec<u8> {
    ironrdp_core::encode_vec(pdu).expect("encode")
}

#[test]
fn a_dynamic_channel_message_may_not_declare_more_than_the_bound() {
    let mut server = dvc_open();
    let first = DrdynvcClientPdu::Data(DrdynvcDataPdu::DataFirst(
        DataFirstPdu::new(0, 9 * 1024 * 1024, vec![0; 1024]),
    ));
    assert!(SvcProcessor::process(&mut server, &encode(&first)).is_err());

    let first = DrdynvcClientPdu::Data(DrdynvcDataPdu::DataFirst(
        DataFirstPdu::new(0, 2048, vec![0; 1024]),
    ));
    SvcProcessor::process(&mut server, &encode(&first))
        .expect("a message under the bound");
    let rest = DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
        0,
        vec![0; 1024],
    )));
    SvcProcessor::process(&mut server, &encode(&rest)).expect("its end");
}
