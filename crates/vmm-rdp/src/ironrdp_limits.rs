// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a client that logged in may make the server keep, when the bridge
//! no longer limits what comes in.

use std::time::Duration;

use ironrdp_dvc::pdu::{
    DataFirstPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu,
};

use crate::testclient::{run, Client, Seen};
use crate::tests::{config, free_addr, start};

const MIB: usize = 1024 * 1024;

const FLAG_FIRST: u32 = 0x1;

/// How long a server that means to refuse something gets to do it.
const REFUSAL: Duration = Duration::from_millis(500);

/// The channel that carries the dynamic ones is static, but IronRDP takes
/// its bound from theirs. No channel this server offers has the static
/// bound for its own.
#[test]
fn a_drdynvc_message_may_not_declare_more_than_the_bound() {
    let addr = free_addr();
    let server = start(config(addr)).expect("start");
    run(async {
        let mut client = Client::login(addr, "secret").await.expect("login");
        client.send_chunk(7 * MIB, FLAG_FIRST, &[0; 1024]).await;
        assert!(client.stays_open(REFUSAL).await, "7 MiB");

        drop(client);

        let mut client = Client::login(addr, "secret").await.expect("login");
        client.send_chunk(9 * MIB, FLAG_FIRST, &[0; 1024]).await;
        assert!(!client.stays_open(REFUSAL).await, "9 MiB");
    });
    server.shutdown();
}

/// The server offers this channel to every client, and IronRDP gives it
/// no bound of its own.
const ECHO: &str = "ECHO";

#[test]
fn a_dynamic_channel_message_may_not_declare_more_than_the_bound() {
    let addr = free_addr();
    let server = start(config(addr)).expect("start");
    run(async {
        for (declared, refused) in [(7 * MIB, false), (9 * MIB, true)] {
            let mut client =
                Client::login(addr, "secret").await.expect("login");
            let id = client.open(ECHO).await;
            let first = DataFirstPdu::new(id, declared as u32, vec![0; 1024]);
            client
                .send(&DrdynvcClientPdu::Data(DrdynvcDataPdu::DataFirst(first)))
                .await;
            let mut closed = false;
            while let Some(seen) = client.next(REFUSAL).await {
                assert_ne!(seen, Seen::Closed, "the session ended");
                if let Seen::Dynamic(DrdynvcServerPdu::Close(close)) = seen {
                    closed |= close.channel_id() == id;
                }
            }
            assert_eq!(closed, refused, "{declared} bytes");
        }
    });
    server.shutdown();
}
