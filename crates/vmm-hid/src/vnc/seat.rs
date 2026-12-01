// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The clients the VNC server has accepted, and the one it serves.
//!
//! A client takes the seat only once it has passed the security step,
//! so a connection alone ends no session. Clients still in the
//! handshake are capped; past the cap the oldest is dropped, so a
//! viewer that reconnects is never locked out by sockets that never
//! speak.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use super::{handle_vnc_client, is_expected_disconnect, VncServer};

/// Clients that may be in the handshake at once.
pub(super) const HANDSHAKES_MAX: usize = 4;

/// The client being served, if any.
#[derive(Default)]
pub(super) struct Seat {
    holder: Mutex<Option<Holder>>,
    left: Condvar,
}

struct Holder {
    id: u64,
    stream: UnixStream,
    gone: Arc<AtomicBool>,
}

impl Seat {
    fn holder(&self) -> std::sync::MutexGuard<'_, Option<Holder>> {
        self.holder.lock().expect("vnc: seat lock")
    }

    /// Seat `holder`: end the client that has the seat and wait for it
    /// to leave, so no two clients are ever served at once.
    fn take(&self, holder: Holder, log: &slog::Logger) {
        let mut seated = self.holder();
        let mut ended = None;
        while let Some(old) = seated.as_ref() {
            if ended != Some(old.id) {
                // One that already went away was logged as disconnected.
                if !old.gone.load(Ordering::Acquire) {
                    slog::info!(log, "VNC client replaced by a new one");
                }
                let _ = old.stream.shutdown(Shutdown::Both);
                ended = Some(old.id);
            }
            seated = self.left.wait(seated).expect("vnc: seat lock");
        }
        *seated = Some(holder);
    }

    fn leave(&self, id: u64) {
        let mut seated = self.holder();
        if seated.as_ref().is_some_and(|h| h.id == id) {
            *seated = None;
            self.left.notify_all();
        }
    }
}

/// An accepted client, on a thread of its own so the server goes on
/// accepting.
struct Client {
    /// Shut down to end the connection, which wakes the client's thread
    /// from whatever it waits on.
    stream: UnixStream,
    thread: thread::JoinHandle<()>,
    /// Set once the client has the seat.
    seated: Arc<AtomicBool>,
    /// Its connection was shut down; its thread may not have left yet.
    dropped: bool,
}

impl Client {
    fn serve(
        srv: &Arc<VncServer>,
        id: u64,
        stream: UnixStream,
    ) -> Option<Self> {
        let clones = stream
            .try_clone()
            .and_then(|ours| Ok((ours, stream.try_clone()?)));
        let (ours, theirs) = match clones {
            Ok(c) => c,
            Err(e) => {
                slog::warn!(srv.log, "VNC client not served"; "error" => %e);
                return None;
            }
        };
        let server = Arc::clone(srv);
        let seated = Arc::new(AtomicBool::new(false));
        let set_seated = Arc::clone(&seated);
        let spawned = thread::Builder::new().name("vnc-client".into()).spawn(
            move || {
                slog::info!(server.log, "VNC client connected");
                let gone = Arc::new(AtomicBool::new(false));
                let holder = Holder {
                    id,
                    stream: theirs,
                    gone: Arc::clone(&gone),
                };
                let admitted = || {
                    server.seat.take(holder, &server.log);
                    set_seated.store(true, Ordering::Release);
                };
                if let Err(e) = handle_vnc_client(&server, stream, admitted) {
                    if !is_expected_disconnect(&e) {
                        slog::warn!(server.log, "VNC client error"; "error" => %e);
                    }
                }
                gone.store(true, Ordering::Release);
                slog::info!(server.log, "VNC client disconnected");
                server.seat.leave(id);
            },
        );
        match spawned {
            Ok(thread) => Some(Self {
                stream: ours,
                thread,
                seated,
                dropped: false,
            }),
            Err(e) => {
                slog::warn!(srv.log, "VNC client not served"; "error" => %e);
                None
            }
        }
    }

    /// Whether the client is still in the handshake.
    fn in_handshake(&self) -> bool {
        !self.dropped
            && !self.seated.load(Ordering::Acquire)
            && !self.thread.is_finished()
    }

    fn finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Shut the connection down; its thread leaves on its own.
    fn drop_connection(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        self.dropped = true;
    }

    /// End the connection and wait for its thread.
    fn end(mut self, log: &slog::Logger) {
        self.drop_connection();
        if self.thread.join().is_err() {
            slog::warn!(log, "VNC client thread panicked");
        }
    }
}

/// Every accepted client: the one seated and those in the handshake.
#[derive(Default)]
pub(super) struct Clients {
    next_id: u64,
    live: Vec<Client>,
}

impl Clients {
    /// Serve `stream`, after reaping the clients that left and dropping
    /// the oldest handshake past [`HANDSHAKES_MAX`].
    pub(super) fn accept(&mut self, srv: &Arc<VncServer>, stream: UnixStream) {
        let (done, live): (Vec<_>, Vec<_>) = std::mem::take(&mut self.live)
            .into_iter()
            .partition(Client::finished);
        self.live = live;
        for client in done {
            client.end(&srv.log);
        }
        let mut waiting: Vec<&mut Client> =
            self.live.iter_mut().filter(|c| c.in_handshake()).collect();
        while waiting.len() >= HANDSHAKES_MAX {
            slog::info!(srv.log, "VNC client dropped in the handshake");
            waiting.remove(0).drop_connection();
        }
        let id = self.next_id;
        self.next_id += 1;
        if let Some(client) = Client::serve(srv, id, stream) {
            self.live.push(client);
        }
    }

    pub(super) fn end_all(&mut self, log: &slog::Logger) {
        for client in self.live.drain(..) {
            client.end(log);
        }
    }
}
