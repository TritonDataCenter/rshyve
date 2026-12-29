// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A client for the tests: IronRDP's own, over TCP and TLS.

use std::net::SocketAddr;
use std::time::Duration;

use ironrdp_connector::sspi::generator::NetworkRequest;
use ironrdp_connector::{
    ClientConnector, Config, ConnectionOutcome, ConnectorResult, Credentials,
    DesktopSize, ServerName,
};
use ironrdp_dvc::pdu::{
    CapabilitiesResponsePdu, CapsVersion, CreateResponsePdu, CreationStatus,
    DataPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu,
};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::pdu::{
    CapabilitiesAdvertisePdu, CapabilitiesV107Flags, CapabilitySet, GfxPdu,
};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp_pdu::input::fast_path::{
    FastPathInput, FastPathInputEvent, KeyboardFlags,
};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_pdu::rdp::headers::{
    decode_io_channel, IoChannelPdu, ShareDataPdu,
};
use ironrdp_pdu::rdp::server_error_info::ErrorInfo;
use ironrdp_pdu::Action;
use ironrdp_tls::TlsStream;
use ironrdp_tokio::{FramedWrite as _, NetworkClient, TokioFramed, Upgraded};
use tokio::net::TcpStream;

/// Every wait of a test gives up after this.
pub(crate) const PATIENCE: Duration = Duration::from_secs(10);

/// Only Kerberos would ask it for anything.
struct NoNetwork;

impl NetworkClient for NoNetwork {
    async fn send(&mut self, _: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        panic!("a TLS login needs no other network");
    }
}

/// A logged-in client.
pub(crate) struct Client {
    framed: Framed,
    user_channel: u16,
    /// The static channel that carries the dynamic ones.
    drdynvc: u16,
    io_channel: u16,
}

/// What a client saw next.
#[derive(Debug, PartialEq)]
pub(crate) enum Seen {
    Pdu,
    /// A picture or pointer update.
    Graphics,
    /// On the channel that carries the dynamic ones.
    Dynamic(DrdynvcServerPdu),
    /// The server said why it is about to end the session.
    Error(ErrorInfo),
    Closed,
}

fn config(password: &str) -> Config {
    #[expect(deprecated, reason = "the struct has no constructor")]
    Config {
        desktop_size: DesktopSize {
            width: 64,
            height: 48,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: false,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: "user".into(),
            password: password.into(),
        },
        domain: None,
        client_build: 0,
        client_name: "test".into(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        performance_flags: PerformanceFlags::empty(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        dynamic_time_zone: None,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: true,
        rdp_version: RdpVersion::V10_12,
    }
}

/// Run a test's client side.
pub(crate) fn run<F: std::future::Future>(test: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test)
}

/// Connect to `addr`, once it listens.
pub(crate) async fn dial(addr: SocketAddr) -> TcpStream {
    let try_until_up = async {
        loop {
            if let Ok(stream) = TcpStream::connect(addr).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(PATIENCE, try_until_up)
        .await
        .expect("never listened")
}

type Framed = TokioFramed<TlsStream<TcpStream>>;

/// Connect to `addr` and go as far as TLS.
async fn upgrade(
    addr: SocketAddr,
    password: &str,
) -> Result<(Upgraded, ClientConnector, Framed), String> {
    let stream = dial(addr).await;
    let local = stream.local_addr().expect("local address");
    let mut connector = ClientConnector::new(config(password), local)
        .with_static_channel(DrdynvcClient::new());
    let mut framed = TokioFramed::new(stream);
    let upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let (tls, _) =
        ironrdp_tls::upgrade(framed.into_inner_no_leftover(), "localhost")
            .await
            .map_err(|e| e.to_string())?;
    let upgraded = ironrdp_tokio::mark_as_upgraded(upgrade, &mut connector);
    Ok((upgraded, connector, TokioFramed::new(tls)))
}

/// A client that completed the TLS handshake and goes no further.
pub(crate) async fn secure(addr: SocketAddr) -> Framed {
    upgrade(addr, "").await.expect("the TLS handshake").2
}

impl Client {
    /// Log in as the one user with `password`; the error if refused.
    pub(crate) async fn login(
        addr: SocketAddr,
        password: &str,
    ) -> Result<Self, String> {
        tokio::time::timeout(PATIENCE, Self::try_login(addr, password))
            .await
            .expect("the login neither passed nor failed")
    }

    async fn try_login(
        addr: SocketAddr,
        password: &str,
    ) -> Result<Self, String> {
        let (upgraded, connector, mut framed) = upgrade(addr, password).await?;
        let outcome = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut NoNetwork,
            ServerName::new("localhost"),
            Vec::new(),
            None,
        )
        .await
        .map_err(|e| format!("{e:?}"))?;
        let ConnectionOutcome::Connected(result) = outcome else {
            panic!("redirected");
        };
        let drdynvc = result
            .static_channels
            .get_channel_id_by_type::<DrdynvcClient>()
            .expect("the server joined drdynvc");
        Ok(Self {
            framed,
            user_channel: result.user_channel_id,
            drdynvc,
            io_channel: result.io_channel_id,
        })
    }

    /// The next thing the server sends, or `None` if it sends nothing for
    /// `wait`.
    pub(crate) async fn next(&mut self, wait: Duration) -> Option<Seen> {
        let read = tokio::time::timeout(wait, self.framed.read_pdu())
            .await
            .ok()?;
        let Ok((action, frame)) = read else {
            return Some(Seen::Closed);
        };
        if matches!(action, Action::X224) {
            return Some(self.seen(&frame).unwrap_or(Seen::Pdu));
        }
        Some(Seen::Graphics)
    }

    /// `frame`, if a test tells it apart.
    fn seen(&self, frame: &[u8]) -> Option<Seen> {
        let ctx = ironrdp_pdu::mcs::decode_send_data_indication(frame).ok()?;
        if ctx.channel_id == self.drdynvc {
            // Past CHANNEL_PDU_HEADER.
            let pdu = ironrdp_core::decode(ctx.user_data.get(8..)?).ok()?;
            return Some(Seen::Dynamic(pdu));
        }
        if ctx.channel_id != self.io_channel {
            return None;
        }
        match decode_io_channel(ctx).ok()? {
            IoChannelPdu::Data(data) => match data.pdu {
                ShareDataPdu::ServerSetErrorInfo(info) => {
                    Some(Seen::Error(info.0))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Open the dynamic channel `name`, which the server offers. Its id.
    pub(crate) async fn open(&mut self, name: &str) -> u32 {
        loop {
            match self.next(PATIENCE).await.expect("the server went quiet") {
                Seen::Dynamic(DrdynvcServerPdu::Capabilities(_)) => {
                    let caps = CapabilitiesResponsePdu::new(CapsVersion::V1);
                    self.send(&DrdynvcClientPdu::Capabilities(caps)).await;
                }
                Seen::Dynamic(DrdynvcServerPdu::Create(create)) => {
                    let id = create.channel_id();
                    let wanted = create.channel_name() == name;
                    let status = if wanted {
                        CreationStatus::OK
                    } else {
                        CreationStatus::NO_LISTENER
                    };
                    self.send(&DrdynvcClientPdu::Create(
                        CreateResponsePdu::new(id, status),
                    ))
                    .await;
                    if wanted {
                        return id;
                    }
                }
                Seen::Closed => panic!("closed before it offered {name}"),
                _ => {}
            }
        }
    }

    /// Press the key with scan code `key`, then the left button at `at`.
    pub(crate) async fn press_and_click(&mut self, key: u8, at: (u16, u16)) {
        let input = FastPathInput::new(vec![
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), key),
            FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::LEFT_BUTTON | PointerFlags::DOWN,
                number_of_wheel_rotation_units: 0,
                x_position: at.0,
                y_position: at.1,
            }),
        ])
        .expect("two events");
        let bytes = ironrdp_core::encode_vec(&input).expect("encode input");
        self.framed.write_all(&bytes).await.expect("send");
    }

    /// Open EGFX as the macOS client does, and read to the end of the
    /// first frame.
    pub(crate) async fn egfx_frame(&mut self) {
        let id = self.open("Microsoft::Windows::RDS::Graphics").await;
        let caps =
            CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE,
            }]);
        let caps =
            ironrdp_core::encode_vec(&GfxPdu::CapabilitiesAdvertise(caps))
                .expect("encode caps");
        self.send(&DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            id, caps,
        ))))
        .await;

        let mut zgfx = ironrdp_graphics::zgfx::Decompressor::new();
        let mut message = Vec::new();
        let mut total = 0;
        loop {
            let seen = self.next(PATIENCE).await.expect("no frame");
            let part = match seen {
                Seen::Dynamic(DrdynvcServerPdu::Data(part)) => part,
                Seen::Closed => panic!("closed before a frame"),
                _ => continue,
            };
            if part.channel_id() != id {
                continue;
            }
            match part {
                DrdynvcDataPdu::DataFirst(first) => {
                    total = first.length() as usize;
                    message = first.into_data();
                }
                DrdynvcDataPdu::Data(data) => {
                    message.extend(data.into_data());
                }
                other => panic!("compressed by drdynvc: {other:?}"),
            }
            if message.len() < total {
                continue;
            }
            total = 0;
            let mut pdu = Vec::new();
            zgfx.decompress(&std::mem::take(&mut message), &mut pdu)
                .expect("unwrap");
            if let GfxPdu::EndFrame(_) =
                ironrdp_core::decode(&pdu).expect("an EGFX PDU")
            {
                return;
            }
        }
    }

    /// Send `pdu` on the channel that carries the dynamic ones.
    pub(crate) async fn send(&mut self, pdu: &DrdynvcClientPdu) {
        const FIRST_AND_LAST: u32 = 0b11;
        let data = ironrdp_core::encode_vec(pdu).expect("encode");
        self.send_chunk(data.len(), FIRST_AND_LAST, &data).await;
    }

    /// Read until the server closes the connection. The reason it gave,
    /// if any.
    pub(crate) async fn until_closed(&mut self) -> Option<ErrorInfo> {
        let mut why = None;
        let drain = async {
            loop {
                match self.next(PATIENCE).await.expect("the server went quiet")
                {
                    Seen::Closed => return,
                    Seen::Error(e) => why = Some(e),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(PATIENCE, drain)
            .await
            .expect("the server never closed the connection");
        why
    }

    /// Whether the connection is still open after `wait`.
    pub(crate) async fn stays_open(&mut self, wait: Duration) -> bool {
        let closes = async {
            while !matches!(self.next(wait).await, Some(Seen::Closed)) {}
        };
        tokio::time::timeout(wait, closes).await.is_err()
    }

    /// Send `data` as one chunk of a message of `total` bytes on the
    /// static channel that carries the dynamic ones.
    pub(crate) async fn send_chunk(
        &mut self,
        total: usize,
        flags: u32,
        data: &[u8],
    ) {
        let mut user_data = Vec::new();
        let total = u32::try_from(total).expect("a chunk's total");
        user_data.extend_from_slice(&total.to_le_bytes());
        user_data.extend_from_slice(&flags.to_le_bytes());
        user_data.extend_from_slice(data);
        let pdu = ironrdp_pdu::x224::X224(ironrdp_pdu::mcs::SendDataRequest {
            initiator_id: self.user_channel,
            channel_id: self.drdynvc,
            user_data: user_data.into(),
        });
        let bytes = ironrdp_core::encode_vec(&pdu).expect("encode a chunk");
        self.framed.write_all(&bytes).await.expect("send");
    }
}
