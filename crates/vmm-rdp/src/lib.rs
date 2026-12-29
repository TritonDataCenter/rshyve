// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An RDP server for one display, on IronRDP.
//!
//! The server runs on its own thread with its own single-threaded tokio
//! runtime, so nothing else in the VMM has to be async. It reads the
//! display through [`DisplaySource`] and delivers input through the
//! [`InputBroker`], as the VNC server does. It plays the guest's audio
//! over the rdpsnd channel, as the sink bound to an [`AudioBroker`].
//!
//! One client at a time has the display: a login takes it from the
//! client before it.
//!
//! The server insists on TLS and on one fixed username and password,
//! whether it listens on TCP or on a 0600 Unix socket.

mod bridge;
mod display;
mod egfx;
mod input;
mod peer;
mod progressive;
mod rlgr1;
mod sound;
mod trace;

#[cfg(test)]
mod ironrdp_limits;
#[cfg(test)]
mod testclient;
#[cfg(test)]
mod testsupport;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use ironrdp_pdu::rdp::capability_sets::{
    server_codecs_capabilities, BitmapCodecs, Codec, CodecProperty, NsCodec,
};
use ironrdp_server::{
    CredentialDecision, CredentialValidationError, CredentialValidator,
    Credentials, TlsIdentityCtx,
};
use tokio::sync::Notify;
use vmm_core::ratelimit::TokenBucket;
use vmm_devices::audio::AudioBroker;
use vmm_devices::display::DisplaySource;
use vmm_devices::InputBroker;

/// Where the RDP server listens.
pub use vmm_core::listen::Listen;

/// How to serve RDP.
pub struct RdpConfig {
    /// Where to listen.
    pub addr: Listen,
    /// TLS certificate and private key, PEM.
    pub cert: PathBuf,
    pub key: PathBuf,
    /// The one account a client must present.
    pub username: String,
    pub password: String,
}

/// The bitmap codecs the server offers: IronRDP's defaults, RemoteFX
/// among them, which Windows and FreeRDP clients take, and NSCodec,
/// the only one the macOS Windows App offers. The client picks.
fn codecs() -> anyhow::Result<BitmapCodecs> {
    let mut codecs = server_codecs_capabilities(&[])
        .map_err(|e| anyhow::anyhow!("RDP: the default codec list: {e}"))?;
    codecs.0.push(Codec {
        // The client assigns codec ids; a server entry carries 0.
        id: 0,
        property: CodecProperty::NsCodec(NsCodec {
            is_dynamic_fidelity_allowed: true,
            is_subsampling_allowed: true,
            color_loss_level: 3,
        }),
    });
    Ok(codecs)
}

/// The environment variable that sets how much of IronRDP's own
/// logging reaches the VMM's log: error, warn, info (the default),
/// debug or trace.
pub const TRACE_ENV: &str = "VMM_RDP_TRACE";

fn trace_level(log: &slog::Logger) -> tracing::Level {
    match std::env::var(TRACE_ENV) {
        Err(_) => tracing::Level::INFO,
        Ok(value) => value.parse().unwrap_or_else(|_| {
            slog::warn!(log, "RDP trace level not understood, using info";
                "variable" => TRACE_ENV, "value" => value);
            tracing::Level::INFO
        }),
    }
}

/// Accepts the one account, lifts the connection's pre-login limits and
/// gives it the display. Compares in constant time, unlike IronRDP's
/// exact-match validator.
///
/// IronRDP's own takeover (`ConnectionPolicy::Preempt`) is not used: with
/// TLS and no NLA, it ends the session for anyone who completes a TLS
/// handshake, before the password arrives.
struct Admit {
    account: Credentials,
    budget: Arc<bridge::InboundBudget>,
    peer: Arc<peer::Peer>,
    /// The connection's place among those not logged in.
    waiting: Mutex<Option<peer::Place>>,
    screen: Arc<Screen>,
}

/// What the client that is logged in has.
struct Screen {
    seat: peer::Seat,
    sound: Arc<sound::Sound>,
    egfx: Arc<egfx::Egfx>,
    log: slog::Logger,
}

#[async_trait::async_trait]
impl CredentialValidator for Admit {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        let user = same(&credentials.username, &self.account.username);
        let password = same(&credentials.password, &self.account.password);
        let domain = same(
            credentials.domain.as_deref().unwrap_or(""),
            self.account.domain.as_deref().unwrap_or(""),
        );
        if user & password & domain {
            self.budget.lift();
            let place = self.waiting.lock().expect("rdp: login place").take();
            if self.screen.seat.take(&self.peer, place).await {
                slog::info!(
                    self.screen.log,
                    "RDP login took over from the one before"
                );
            }
            self.screen.sound.log_in(&self.peer);
            self.screen.egfx.log_in(&self.peer);
            Ok(CredentialDecision::Accept)
        } else {
            // The place stays taken, which slows down guessing.
            tokio::time::sleep(REJECTED_HOLD).await;
            Ok(CredentialDecision::Reject)
        }
    }
}

/// Whether `a` and `b` are equal, in time that depends only on their
/// lengths.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    std::hint::black_box(diff) == 0
}

/// Serve the connections that reach `listener`, each in a task of its own
/// on a server `new_server` builds for it. A fresh server per connection
/// drops whatever the last one left queued. Must run in a `LocalSet`.
async fn serve(
    listener: bridge::Listener,
    new_server: impl Fn(&Connection, peer::Place) -> ironrdp_server::RdpServer,
    log: &slog::Logger,
) {
    let rt = tokio::runtime::Handle::current();
    let logins = peer::Logins::new();
    let accepts = TokenBucket::new(ACCEPT_BURST, ACCEPT_EVERY);
    let mut failing = false;
    loop {
        while !accepts.take() {
            tokio::time::sleep(ACCEPT_POLL).await;
        }
        let conn = loop {
            match listener.try_accept() {
                Ok(Some(conn)) => {
                    failing = false;
                    break conn;
                }
                Ok(None) => tokio::time::sleep(ACCEPT_POLL).await,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    if !failing {
                        slog::warn!(log, "RDP accept failed"; "error" => %e);
                        failing = true;
                    }
                    tokio::time::sleep(ACCEPT_POLL).await;
                }
            }
        };
        let from = conn.from();
        let conn = match connect(conn, &rt, log) {
            Ok(c) => c,
            Err(e) => {
                slog::warn!(log, "RDP connection not bridged"; "error" => %e);
                continue;
            }
        };
        let place = logins.enter(&conn.peer, from).await;
        let server = new_server(&conn, place);
        tokio::task::spawn_local(attend(conn, server, log.clone()));
    }
}

/// Serve one connection until it ends or another login takes over.
async fn attend(
    conn: Connection,
    server: ironrdp_server::RdpServer,
    log: slog::Logger,
) {
    // Locals drop last to first: what the connection had goes, and then
    // the next one hears of it.
    let over = peer::Over(Arc::clone(&conn.peer));
    let mut server = server;
    let Connection {
        stream,
        closer,
        budget,
        ..
    } = conn;
    let Some(watcher) = Watcher::spawn(budget, closer, LIMITS, &log) else {
        return;
    };
    if let Some(Err(e)) = over.0.run(server.run_connection(stream)).await {
        slog::warn!(log, "RDP connection ended"; "error" => format!("{e:#}"));
    }
    watcher.finish(&log);
}

/// One accepted connection: the stream its server reads, and what the
/// bridge shares with the server and the watchdog.
struct Connection {
    stream: tokio::io::DuplexStream,
    closer: bridge::Closer,
    budget: Arc<bridge::InboundBudget>,
    peer: Arc<peer::Peer>,
}

/// Bridge `conn`, with the budget and backlog its server is then given.
fn connect(
    conn: bridge::Conn,
    rt: &tokio::runtime::Handle,
    log: &slog::Logger,
) -> std::io::Result<Connection> {
    let budget = Arc::new(bridge::InboundBudget::new(PRE_LOGIN_BYTES));
    let backlog = Arc::new(bridge::OutboundBacklog::new());
    let (stream, closer) = bridge::bridge(
        conn,
        rt,
        log,
        Arc::clone(&budget),
        Arc::clone(&backlog),
    )?;
    Ok(Connection {
        stream,
        closer,
        budget,
        peer: peer::Peer::new(backlog),
    })
}

/// How often the listener is checked for a new connection.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

/// How many connections are taken at once, and how often one more after
/// that. Each can cost this thread a TLS handshake, or a password check,
/// while it serves the session.
const ACCEPT_BURST: u32 = 16;
const ACCEPT_EVERY: Duration = Duration::from_millis(100);

/// How long a wrong password goes unanswered.
const REJECTED_HOLD: Duration = Duration::from_secs(1);

/// How long a client may take to log in, and how long a write to it may
/// stall. A client that does neither would hold one of the few places for
/// logging in, or a session no one sees.
#[derive(Debug, Clone, Copy)]
struct Limits {
    login: Duration,
    write_stall: Duration,
}

const LIMITS: Limits = Limits {
    login: Duration::from_secs(30),
    write_stall: Duration::from_secs(30),
};

/// Watches one connection from a thread of its own, so that a server task
/// that never yields cannot keep its socket open. Dropping the closer when
/// the watch ends shuts the socket down, which ends the bridge threads.
struct Watcher {
    done: mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}

impl Watcher {
    fn spawn(
        budget: Arc<bridge::InboundBudget>,
        closer: bridge::Closer,
        limits: Limits,
        log: &slog::Logger,
    ) -> Option<Self> {
        let (done, until) = mpsc::channel();
        let watch_log = log.clone();
        let spawned = thread::Builder::new()
            .name("rdp-watch".into())
            .spawn(move || {
                if let Some(why) = watchdog(&budget, &closer, limits, &until) {
                    slog::info!(watch_log, "RDP connection dropped"; "reason" => why);
                }
            });
        match spawned {
            Ok(thread) => Some(Self { done, thread }),
            Err(e) => {
                slog::warn!(log, "RDP connection not watched"; "error" => %e);
                None
            }
        }
    }

    /// Ends the watch once the connection is over, and shuts its socket.
    fn finish(self, log: &slog::Logger) {
        drop(self.done);
        if self.thread.join().is_err() {
            slog::warn!(log, "RDP watchdog thread panicked");
        }
    }
}

/// Returns why a connection should be dropped, once it should be, or
/// `None` once `until` says the connection is over.
fn watchdog(
    budget: &bridge::InboundBudget,
    closer: &bridge::Closer,
    limits: Limits,
    until: &mpsc::Receiver<()>,
) -> Option<&'static str> {
    let login_by = Instant::now() + limits.login;
    loop {
        match until.recv_timeout(WATCH_TICK) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
        if !budget.lifted() && Instant::now() >= login_by {
            return Some("no login in time");
        }
        if closer
            .stalled_for()
            .is_some_and(|waited| waited >= limits.write_stall)
        {
            return Some("client stopped reading");
        }
    }
}

const WATCH_TICK: Duration = Duration::from_millis(250);

/// The largest message a client may send on one channel after it logs in,
/// when the bridge no longer limits it. IronRDP's own bound is what the
/// client declares, up to 4 GiB, and it keeps the parts until the end.
const MAX_CHANNEL_MESSAGE: usize = 8 * 1024 * 1024;

/// What a client may send before it logs in. Setup is a few tens of
/// kilobytes; a client's bitmap-cache lists can add a few hundred more.
const PRE_LOGIN_BYTES: u64 = 4 * 1024 * 1024;

/// An RDP server for one display, on its own thread.
pub struct RdpServer {
    stop: Arc<Notify>,
    thread: Mutex<Option<Running>>,
    log: slog::Logger,
}

/// The server thread, and a channel that disconnects when it leaves.
struct Running {
    thread: thread::JoinHandle<()>,
    exited: mpsc::Receiver<()>,
}

/// How long [`RdpServer::shutdown`] waits for the server thread. A server
/// task that never yields would otherwise hang the VM's halt.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

impl RdpServer {
    /// Serve `source` on a thread called `name`, and bind this server
    /// as `audio`'s sink.
    ///
    /// # Errors
    ///
    /// Returns an error if the certificate or key cannot be loaded, the
    /// runtime cannot be built or the thread cannot start. Errors while
    /// listening or serving are logged.
    pub fn start(
        name: &str,
        source: Arc<dyn DisplaySource>,
        input: Arc<InputBroker>,
        audio: &AudioBroker,
        config: RdpConfig,
        log: slog::Logger,
    ) -> anyhow::Result<Arc<Self>> {
        let tls = TlsIdentityCtx::init_from_paths(&config.cert, &config.key)
            .context("RDP: loading the TLS certificate and key")?
            .make_acceptor()
            .context("RDP: building the TLS acceptor")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .context("RDP: building the runtime")?;

        let stop = Arc::new(Notify::new());
        let srv = Arc::new(Self {
            stop: Arc::clone(&stop),
            thread: Mutex::new(None),
            log: log.clone(),
        });

        let credentials = Credentials {
            username: config.username,
            password: config.password,
            domain: None,
        };
        let listen = config.addr;
        let listener = bridge::Listener::bind(&listen)?;
        // IronRDP's builder wants an address, which it binds only in a
        // run() this server never calls.
        let addr = match &listen {
            Listen::Tcp(addr) => *addr,
            Listen::Unix(_) => SocketAddr::from(([127, 0, 0, 1], 0)),
        };
        let codecs = codecs()?;
        let sound = sound::Sound::new();
        let sink = Arc::clone(&sound);
        let level = trace_level(&log);
        // Frames are encoded on a thread of their own: the server loop
        // sends the audio, and a frame encoded there stalled it.
        let egfx = egfx::Egfx::new(log.new(slog::o!()));
        let egfx_worker = egfx
            .start_worker(Arc::clone(&source))
            .context("RDP: spawning the EGFX worker")?;
        let (exiting, exited) = mpsc::channel::<()>();
        let handle = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _exiting = exiting;
                // IronRDP's own reports (a rejected login, a failed
                // handshake) reach the VMM's log only through this. The
                // runtime runs every task on this thread.
                let _trace = tracing::subscriber::set_default(
                    trace::SlogSubscriber::new(log.new(slog::o!()), level),
                );
                // Stops when this thread does.
                let _egfx_worker = egfx_worker;
                let screen = Arc::new(Screen {
                    seat: peer::Seat::default(),
                    sound: Arc::clone(&sound),
                    egfx: Arc::clone(&egfx),
                    log: log.clone(),
                });
                let new_server = |conn: &Connection, waiting: peer::Place| {
                    ironrdp_server::RdpServer::builder()
                        .with_addr(addr)
                        .with_tls(tls.clone())
                        .with_input_handler(input::Input::new(
                            Arc::clone(&input),
                            Arc::clone(&source),
                            log.clone(),
                        ))
                        .with_display_handler(display::Display {
                            source: Arc::clone(&source),
                            egfx: Some(Arc::clone(&egfx)),
                            log: log.clone(),
                        })
                        .with_credential_validator(Some(Arc::new(Admit {
                            account: credentials.clone(),
                            budget: Arc::clone(&conn.budget),
                            peer: Arc::clone(&conn.peer),
                            waiting: Mutex::new(Some(waiting)),
                            screen: Arc::clone(&screen),
                        })))
                        .with_bitmap_codecs(codecs.clone())
                        .with_max_static_channel_message_size(
                            MAX_CHANNEL_MESSAGE,
                        )
                        .with_max_dynamic_channel_message_size(
                            MAX_CHANNEL_MESSAGE,
                        )
                        .with_sound_factory(Some(Box::new(
                            sound::Factory::new(
                                Arc::clone(&sound),
                                Arc::clone(&conn.peer),
                            ),
                        )))
                        .with_gfx_factory(Some(Box::new(egfx::Factory::new(
                            Arc::clone(&egfx),
                            Arc::clone(&conn.peer),
                        ))))
                        .build()
                };
                // Dropped before the runtime, with every connection.
                let tasks = tokio::task::LocalSet::new();
                tasks.block_on(&runtime, async {
                    slog::info!(log, "RDP server listening"; "addr" => %listen);
                    tokio::select! {
                        () = serve(listener, new_server, &log) => {}
                        () = stop.notified() => {}
                    }
                });
            })
            .context("RDP: spawning the server thread")?;
        *srv.thread.lock().expect("rdp: thread lock") = Some(Running {
            thread: handle,
            exited,
        });
        // Only once the server runs: a failed start leaves the VM's
        // audio with the sink it had.
        audio.set_sink(sink as _);
        Ok(srv)
    }

    /// Stop serving and wait, for at most [`SHUTDOWN_WAIT`], for the server
    /// thread to leave. The listener closes with it, and the connection's
    /// socket is shut down; its two bridge threads exit on their own once
    /// their blocking calls return. A thread that does not leave in time is
    /// left behind, so the caller can go on.
    pub fn shutdown(&self) {
        // A stored permit, so a stop that lands before the server waits
        // on it is not lost.
        self.stop.notify_one();
        let running = self.thread.lock().expect("rdp: thread lock").take();
        if let Some(running) = running {
            running.stop_within(SHUTDOWN_WAIT, &self.log);
        }
    }
}

impl Running {
    /// Waits up to `wait` for the thread to leave; false if it did not.
    fn stop_within(self, wait: Duration, log: &slog::Logger) -> bool {
        match self.exited.recv_timeout(wait) {
            Err(mpsc::RecvTimeoutError::Timeout) => {
                slog::error!(log, "RDP server thread did not stop, left running";
                    "waited" => ?wait);
                false
            }
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                if self.thread.join().is_err() {
                    slog::warn!(log, "RDP server thread panicked");
                }
                true
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;

    use ironrdp_pdu::rdp::server_error_info::{
        ErrorInfo, ProtocolIndependentCode,
    };

    use super::*;
    use crate::testclient::{self, Client, Seen, PATIENCE};
    use crate::testsupport::{FakeDisplay, Recorder};

    /// How long a session has to live on for a test to believe it does.
    const QUIET: Duration = Duration::from_millis(500);

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    pub(crate) fn config(addr: SocketAddr) -> RdpConfig {
        RdpConfig {
            addr: Listen::Tcp(addr),
            cert: fixture("test-cert.pem"),
            key: fixture("test-key.pem"),
            username: "user".into(),
            password: "secret".into(),
        }
    }

    pub(crate) fn start(config: RdpConfig) -> anyhow::Result<Arc<RdpServer>> {
        start_with(config, Arc::new(InputBroker::default()))
    }

    fn start_with(
        config: RdpConfig,
        input: Arc<InputBroker>,
    ) -> anyhow::Result<Arc<RdpServer>> {
        RdpServer::start(
            "rdp-test",
            Arc::new(FakeDisplay::new(64, 48)),
            input,
            &AudioBroker::default(),
            config,
            slog::Logger::root(slog::Discard, slog::o!()),
        )
    }

    /// A port nothing listens on, for a server to take.
    pub(crate) fn free_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .expect("an ephemeral port")
            .local_addr()
            .expect("its address")
    }

    fn connects(addr: SocketAddr) -> bool {
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
    }

    fn bridged(
        rt: &tokio::runtime::Runtime,
    ) -> (
        tempfile::TempDir,
        std::os::unix::net::UnixStream,
        tokio::io::DuplexStream,
        bridge::Closer,
    ) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("s");
        let listener =
            bridge::Listener::bind(&Listen::Unix(path.clone())).expect("bind");
        let client =
            std::os::unix::net::UnixStream::connect(&path).expect("connect");
        let conn = loop {
            if let Some(conn) = listener.try_accept().expect("accept") {
                break conn;
            }
        };
        let log = slog::Logger::root(slog::Discard, slog::o!());
        let budget = Arc::new(bridge::InboundBudget::new(0));
        budget.lift();
        let (server, closer) = bridge::bridge(
            conn,
            rt.handle(),
            &log,
            budget,
            Arc::new(bridge::OutboundBacklog::new()),
        )
        .expect("bridge");
        (dir, client, server, closer)
    }

    fn watch_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
    }

    const SHORT: Limits = Limits {
        login: Duration::from_millis(300),
        write_stall: Duration::from_millis(300),
    };

    /// The backlog a connection's server is given is the one its bridge
    /// takes written bytes off: with two, frames would wait for good
    /// once 32 MiB had gone out.
    #[test]
    fn a_connection_shares_one_backlog_with_its_bridge() {
        use std::io::Read;
        use tokio::io::AsyncWriteExt;

        let rt = watch_runtime();
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("s");
        let listener =
            bridge::Listener::bind(&Listen::Unix(path.clone())).expect("bind");
        let mut client =
            std::os::unix::net::UnixStream::connect(&path).expect("connect");
        let conn = loop {
            if let Some(conn) = listener.try_accept().expect("accept") {
                break conn;
            }
        };
        let log = slog::Logger::root(slog::Discard, slog::o!());
        let mut c = connect(conn, rt.handle(), &log).expect("bridged");
        c.peer.backlog.queued(5);
        rt.block_on(c.stream.write_all(b"hello"))
            .expect("server write");
        let mut got = [0; 5];
        client.read_exact(&mut got).expect("client read");
        let deadline = Instant::now() + Duration::from_secs(5);
        while c.peer.backlog.bytes() != 0 {
            assert!(Instant::now() < deadline, "never taken off");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_client_that_does_not_log_in_is_dropped() {
        let rt = watch_runtime();
        let (_dir, _client, _server, closer) = bridged(&rt);
        let budget = bridge::InboundBudget::new(1024);
        let (_open, until) = mpsc::channel();
        let why = watchdog(&budget, &closer, SHORT, &until);
        assert_eq!(why, Some("no login in time"));
    }

    #[test]
    fn a_logged_in_client_may_sit_idle() {
        let rt = watch_runtime();
        let (_dir, _client, _server, closer) = bridged(&rt);
        let budget = bridge::InboundBudget::new(0);
        budget.lift();
        let (open, until) = mpsc::channel::<()>();
        let ends = thread::spawn(move || {
            thread::sleep(Duration::from_secs(1));
            drop(open);
        });
        let why = watchdog(&budget, &closer, SHORT, &until);
        assert_eq!(why, None, "an idle session was dropped");
        ends.join().expect("the closing thread");
    }

    #[test]
    fn a_client_that_stops_reading_is_dropped() {
        use tokio::io::AsyncWriteExt;
        let rt = watch_runtime();
        let (_dir, _client, mut server, closer) = bridged(&rt);
        let budget = bridge::InboundBudget::new(0);
        budget.lift();
        let handle = rt.handle().clone();
        let flood = thread::spawn(move || {
            let chunk = vec![0u8; 64 * 1024];
            handle.block_on(async {
                while server.write_all(&chunk).await.is_ok() {}
            });
        });
        let (_open, until) = mpsc::channel();
        let why = watchdog(&budget, &closer, SHORT, &until);
        assert_eq!(why, Some("client stopped reading"));
        drop(closer);
        flood.join().expect("the flood thread");
    }

    /// `00 00` is a fast-path PDU of length 0. IronRDP 0.13 spun on it
    /// forever, on the thread the whole server runs on.
    #[test]
    fn a_zero_length_pdu_before_login_ends_the_connection() {
        use std::io::{Read, Write};

        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client = loop {
            if let Ok(c) =
                TcpStream::connect_timeout(&addr, Duration::from_millis(200))
            {
                break c;
            }
            assert!(Instant::now() < deadline, "never listened on {addr}");
            thread::sleep(Duration::from_millis(20));
        };
        client.write_all(&[0, 0]).expect("send");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut buf = [0u8; 64];
        match client.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!("the server answered {n} bytes"),
            Err(e) => assert!(
                !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                ),
                "the connection stayed open: {e}"
            ),
        }

        let started = Instant::now();
        server.shutdown();
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_server_thread_that_does_not_stop_is_left_behind() {
        let (exiting, exited) = mpsc::channel::<()>();
        let (release, held) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let _exiting = exiting;
            let _ = held.recv();
        });
        let log = slog::Logger::root(slog::Discard, slog::o!());
        let started = Instant::now();
        let running = Running { thread, exited };
        assert!(!running.stop_within(Duration::from_millis(200), &log));
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(release);
    }

    /// The whole login, against IronRDP's own client.
    #[test]
    fn only_the_right_password_logs_in() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        testclient::run(async {
            assert!(Client::login(addr, "wrong").await.is_err());
            let mut client = Client::login(addr, "secret").await.expect("in");
            assert!(client.stays_open(Duration::from_millis(300)).await);
        });
        server.shutdown();
    }

    /// A client that logged in gets the picture, and its keys and mouse
    /// reach the guest.
    #[test]
    fn a_client_sees_the_display_and_types() {
        let addr = free_addr();
        let rec = Arc::new(Recorder::default());
        let input = Arc::new(InputBroker::default());
        input.set_keyboard(rec.clone());
        input.set_pointer(rec.clone());
        let server = start_with(config(addr), input).expect("start");
        testclient::run(async {
            let mut client = Client::login(addr, "secret").await.expect("in");
            while client.next(PATIENCE).await.expect("no picture")
                != Seen::Graphics
            {}
            client.press_and_click(0x1e, (63, 0)).await;
            let deadline = Instant::now() + PATIENCE;
            while rec.pointer.lock().unwrap().is_empty() {
                assert!(Instant::now() < deadline, "no input");
                client.next(Duration::from_millis(20)).await;
            }
            assert_eq!(*rec.scancodes.lock().unwrap(), [(true, 0x1e, false)]);
            assert_eq!(*rec.pointer.lock().unwrap(), [(0b001, 0x7FFF, 0)]);

            // The next login does not get a guest with a key and a
            // button held down.
            let _next = Client::login(addr, "secret").await.expect("in");
            assert_eq!(
                *rec.scancodes.lock().unwrap(),
                [(true, 0x1e, false), (false, 0x1e, false)]
            );
            assert_eq!(
                *rec.pointer.lock().unwrap(),
                [(0b001, 0x7FFF, 0), (0, 0x7FFF, 0)]
            );
        });
        server.shutdown();
    }

    /// The newest login gets the display. The client before it is told
    /// why, so that it does not reconnect by itself.
    #[test]
    fn a_login_takes_over_from_the_one_before() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        testclient::run(async {
            let mut last = Client::login(addr, "secret").await.expect("in");
            for _ in 0..3 {
                let next = Client::login(addr, "secret").await.expect("in");
                let why = last.until_closed().await;
                let taken =
                    ProtocolIndependentCode::DisconnectedByOtherconnection;
                assert_eq!(
                    why,
                    Some(ErrorInfo::ProtocolIndependentCode(taken))
                );
                last = next;
            }
            assert!(last.stays_open(QUIET).await, "the newest");
        });
        server.shutdown();
    }

    /// Only the password takes the display. A client without it, or one
    /// that stops half way in, does not disturb the session.
    #[test]
    fn a_client_without_the_password_does_not_take_over() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        testclient::run(async {
            let mut client = Client::login(addr, "secret").await.expect("in");
            assert!(Client::login(addr, "wrong").await.is_err());
            let _silent = testclient::dial(addr).await;
            let _secured = testclient::secure(addr).await;
            assert!(client.stays_open(QUIET).await, "after both");
        });
        server.shutdown();
    }

    /// Clients that connect and say nothing do not keep the right one
    /// out, however many hold their connection open.
    #[test]
    fn silent_clients_do_not_hold_up_a_login() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        testclient::run(async {
            let mut silent = Vec::new();
            for _ in 0..peer::MAX_LOGINS + 2 {
                silent.push(testclient::dial(addr).await);
            }
            let first = Client::login(addr, "secret").await.expect("in");
            // A session holds none of those places.
            let mut second = Client::login(addr, "secret").await.expect("in");
            drop(first);
            assert!(second.stays_open(QUIET).await);
        });
        server.shutdown();
    }

    /// A refused client gives its place back.
    #[test]
    fn wrong_passwords_do_not_use_up_the_places() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        testclient::run(async {
            for _ in 0..2 {
                let wrong = || Client::login(addr, "wrong");
                let (a, b, c, d) =
                    tokio::join!(wrong(), wrong(), wrong(), wrong());
                assert!([a, b, c, d].iter().all(Result::is_err));
            }
            let mut client = Client::login(addr, "secret").await.expect("in");
            assert!(client.stays_open(QUIET).await);
        });
        server.shutdown();
    }

    /// The picture over EGFX, which most clients use, goes to whoever is
    /// logged in, and to the next one after a takeover.
    #[test]
    fn egfx_follows_the_display() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        testclient::run(async {
            let mut first = Client::login(addr, "secret").await.expect("in");
            first.egfx_frame().await;
            let mut second = Client::login(addr, "secret").await.expect("in");
            second.egfx_frame().await;
        });
        server.shutdown();
    }

    #[test]
    fn credentials_must_match_exactly() {
        assert!(same("console", "console"));
        assert!(same("", ""));
        for (a, b) in [("console", "consolf"), ("console", "consol"), ("", "x")]
        {
            assert!(!same(a, b), "{a:?} == {b:?}");
        }
    }

    /// Windows and FreeRDP clients take RemoteFX; the macOS Windows App
    /// offers only NSCodec, and without it falls back to RLE bitmaps.
    #[test]
    fn the_server_offers_remotefx_and_nscodec() {
        let offered = codecs().expect("the codec list");
        let has = |f: fn(&CodecProperty) -> bool| {
            offered.0.iter().any(|c| f(&c.property))
        };
        assert!(has(|p| matches!(p, CodecProperty::RemoteFx(_))));
        assert!(has(|p| matches!(p, CodecProperty::NsCodec(_))));
    }

    /// A bad certificate has to stop the VM at start, not surface at
    /// the first client.
    #[test]
    fn a_missing_certificate_fails_at_start() {
        let mut cfg = config(free_addr());
        cfg.cert = fixture("no-such-cert.pem");
        assert!(start(cfg).is_err());
    }

    #[test]
    fn the_server_listens_until_shut_down() {
        let addr = free_addr();
        let server = start(config(addr)).expect("start");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !connects(addr) {
            assert!(Instant::now() < deadline, "never listened on {addr}");
            thread::sleep(Duration::from_millis(20));
        }

        let started = Instant::now();
        server.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shutdown took {:?}",
            started.elapsed()
        );
        assert!(!connects(addr), "still listening after shutdown");
    }

    #[test]
    fn the_server_listens_on_a_private_unix_socket() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("vm.rdp");
        let mut cfg = config(free_addr());
        cfg.addr = Listen::Unix(path.clone());
        let server = start(cfg).expect("start");

        let mode = std::fs::metadata(&path)
            .expect("the socket")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(
            UnixStream::connect(&path).is_ok(),
            "nothing bound at {}",
            path.display()
        );
        server.shutdown();
    }

    #[test]
    fn listen_names_its_transport() {
        assert_eq!(
            Listen::Unix("/tmp/vm.rdp".into()).to_string(),
            "unix:/tmp/vm.rdp"
        );
        assert_eq!(
            Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 3389))).to_string(),
            "127.0.0.1:3389"
        );
    }
}
