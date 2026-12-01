// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What an RDP client sends before it logs in must never hang or panic
//! the server's reader. The first input byte splits the rest into what
//! arrives before the TLS upgrade and what arrives after it.

#![no_main]

use ironrdp_acceptor::{Acceptor, BeginResult, DesktopSize};
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_pdu::rdp::client_info::Credentials;
use ironrdp_pdu::{FAST_PATH_HINT, RDP_HINT, X224_HINT};
use ironrdp_tokio::TokioFramed;
use libfuzzer_sys::fuzz_target;

type Stream<'a> = tokio::io::Join<&'a [u8], tokio::io::Sink>;

fn framed(bytes: &[u8]) -> TokioFramed<Stream<'_>> {
    TokioFramed::new(tokio::io::join(bytes, tokio::io::sink()))
}

/// Each frame read either fails or consumes at least one byte, so these
/// loops end; a hang shows as a fuzzer timeout.
async fn read_frames(bytes: &[u8]) {
    for hint in [&X224_HINT as &dyn ironrdp_pdu::PduHint, &FAST_PATH_HINT, &RDP_HINT] {
        let mut f = framed(bytes);
        while f.read_by_hint(hint).await.is_ok() {}
    }
    let mut f = framed(bytes);
    while f.read_pdu().await.is_ok() {}
}

async fn accept(before: &[u8], after: &[u8]) {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 64,
            height: 48,
        },
        Vec::new(),
        Some(Credentials {
            username: "user".into(),
            password: "secret".into(),
            domain: None,
        }),
    );
    match ironrdp_acceptor::accept_begin(framed(before), &mut acceptor).await {
        Ok(BeginResult::ShouldUpgrade(_)) => {
            acceptor.mark_security_upgrade_as_done();
            let _ = ironrdp_acceptor::accept_finalize(framed(after), &mut acceptor).await;
        }
        Ok(BeginResult::Continue(_)) | Err(_) => {}
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let split = (usize::from(split) * 8).min(rest.len());
    let (before, after) = rest.split_at(split);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    rt.block_on(async {
        read_frames(rest).await;
        accept(before, after).await;
    });
});
