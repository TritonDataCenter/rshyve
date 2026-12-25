// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Who has the display.
//!
//! Several clients may be connecting, but one at a time is logged in: a
//! login ends the session before it. The sound and EGFX go to the client
//! in the [`Seat`], so a client gets there only once its password was
//! right, and the one before it has left.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use ironrdp_server::{GfxServerHandle, ServerEvent};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::bridge::OutboundBacklog;

/// How long a client that lost the display gets to be told so.
const FAREWELL: Duration = Duration::from_millis(750);

/// One connection, logged in or not.
pub(crate) struct Peer {
    /// Its output not yet written to the client.
    pub(crate) backlog: Arc<OutboundBacklog>,
    /// Where its server loop takes events from.
    events: OnceLock<UnboundedSender<ServerEvent>>,
    /// Its EGFX pipeline, once IronRDP built one.
    pipeline: Mutex<Option<GfxServerHandle>>,
    /// Says the connection has to end now.
    cut: Notify,
    /// Says it has ended.
    over: Notify,
}

impl Peer {
    pub(crate) fn new(backlog: Arc<OutboundBacklog>) -> Arc<Self> {
        Arc::new(Self {
            backlog,
            events: OnceLock::new(),
            pipeline: Mutex::new(None),
            cut: Notify::new(),
            over: Notify::new(),
        })
    }

    /// IronRDP gives every factory of a connection the same sender.
    pub(crate) fn set_events(&self, events: UnboundedSender<ServerEvent>) {
        let _ = self.events.set(events);
    }

    /// Hand `event` to the server loop; false once the connection ended.
    pub(crate) fn send(&self, event: ServerEvent) -> bool {
        self.events.get().is_some_and(|e| e.send(event).is_ok())
    }

    pub(crate) fn set_pipeline(&self, pipeline: GfxServerHandle) {
        *self.pipeline.lock().expect("rdp: pipeline slot") = Some(pipeline);
    }

    pub(crate) fn pipeline(&self) -> Option<GfxServerHandle> {
        self.pipeline.lock().expect("rdp: pipeline slot").clone()
    }

    /// Run `connection` until it ends or loses the display.
    pub(crate) async fn run<T>(
        &self,
        connection: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        tokio::select! {
            ended = connection => Some(ended),
            () = self.cut.notified() => None,
        }
    }

    /// Tell the client that another one took the display, which keeps it
    /// from reconnecting by itself, and end the connection.
    async fn leave(&self) {
        if self.send(ServerEvent::EvictedByOtherConnection) {
            let over = self.over.notified();
            if tokio::time::timeout(FAREWELL, over).await.is_ok() {
                return;
            }
        }
        // It reads nothing, or is still on its way in.
        self.cut.notify_one();
        self.over.notified().await;
    }
}

/// How many clients may be logging in at a time. Each costs threads and
/// up to [`crate::PRE_LOGIN_BYTES`], for anyone who connects.
pub(crate) const MAX_LOGINS: usize = 4;

/// The clients that are logging in, oldest first. Past [`MAX_LOGINS`] the
/// oldest gives way, as on the VNC server, so sockets that never speak do
/// not keep anyone out.
pub(crate) struct Logins {
    places: Arc<Semaphore>,
    waiting: Mutex<VecDeque<Arc<Peer>>>,
}

impl Logins {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            places: Arc::new(Semaphore::new(MAX_LOGINS)),
            waiting: Mutex::default(),
        })
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, VecDeque<Arc<Peer>>> {
        self.waiting.lock().expect("rdp: logins lock")
    }

    /// Let `peer` in. The oldest is cut to make room when there is none,
    /// and is gone before this returns; whether one was.
    pub(crate) async fn enter(
        self: &Arc<Self>,
        peer: &Arc<Peer>,
    ) -> (Place, bool) {
        let free = Arc::clone(&self.places).try_acquire_owned().ok();
        let full = free.is_none();
        let permit = match free {
            Some(permit) => permit,
            None => {
                if let Some(oldest) = self.waiting().front() {
                    oldest.cut.notify_one();
                }
                Arc::clone(&self.places)
                    .acquire_owned()
                    .await
                    .expect("rdp: the places are never closed")
            }
        };
        self.waiting().push_back(Arc::clone(peer));
        let place = Place {
            logins: Arc::clone(self),
            peer: Arc::clone(peer),
            _permit: permit,
        };
        (place, full)
    }
}

/// A client's place among those logging in, until it is dropped.
pub(crate) struct Place {
    logins: Arc<Logins>,
    peer: Arc<Peer>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.logins
            .waiting()
            .retain(|p| !Arc::ptr_eq(p, &self.peer));
    }
}

/// Says that a connection has ended when dropped, a panic included: the
/// next login waits for it.
pub(crate) struct Over(pub(crate) Arc<Peer>);

impl Drop for Over {
    fn drop(&mut self) {
        self.0.over.notify_one();
    }
}

/// Whether `a` is `b`.
pub(crate) fn is(a: Option<&Arc<Peer>>, b: &Arc<Peer>) -> bool {
    a.is_some_and(|a| Arc::ptr_eq(a, b))
}

/// The one connection that is logged in.
#[derive(Default)]
pub(crate) struct Seat(tokio::sync::Mutex<Weak<Peer>>);

impl Seat {
    /// Give the display to `peer`, once whoever had it has left. Whether
    /// someone did.
    pub(crate) async fn take(&self, peer: &Arc<Peer>) -> bool {
        let mut seat = self.0.lock().await;
        let before = seat.upgrade();
        if is(before.as_ref(), peer) {
            return false;
        }
        if let Some(before) = &before {
            before.leave().await;
        }
        *seat = Arc::downgrade(peer);
        before.is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    fn run(test: impl std::future::Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        tokio::task::LocalSet::new().block_on(&rt, async {
            tokio::time::timeout(Duration::from_secs(10), test)
                .await
                .expect("the takeover never ended");
        });
    }

    fn peer() -> Arc<Peer> {
        Peer::new(Arc::new(OutboundBacklog::new()))
    }

    /// A connection stuck on a write to a client that stopped reading
    /// never gets to the event that ends it. The next login does not
    /// wait for it, and starts only once it is gone.
    #[test]
    fn a_stuck_connection_is_cut() {
        run(async {
            let seat = Seat::default();
            let (stuck, next) = (peer(), peer());
            let (events, _unread) = unbounded_channel();
            stuck.set_events(events);
            assert!(!seat.take(&stuck).await, "no one before");

            let order = Rc::new(RefCell::new(Vec::new()));
            let (theirs, ours) = (Rc::clone(&order), order);
            tokio::task::spawn_local(async move {
                let over = Over(stuck);
                let ended = over.0.run(std::future::pending::<()>()).await;
                assert!(ended.is_none());
                theirs.borrow_mut().push("gone");
            });
            assert!(seat.take(&next).await);
            ours.borrow_mut().push("taken");
            assert_eq!(*ours.borrow(), ["gone", "taken"]);
        });
    }

    /// The client before it may be long gone.
    #[test]
    fn a_seat_no_one_holds_is_taken_at_once() {
        run(async {
            let seat = Seat::default();
            let first = peer();
            seat.take(&first).await;
            assert!(!seat.take(&first).await, "it has it already");
            drop(Over(first));
            assert!(!seat.take(&peer()).await);
        });
    }

    /// Two right passwords at once: both get in, one after the other,
    /// and the last one stays.
    #[test]
    fn logins_at_the_same_time_take_turns() {
        run(async {
            let seat = Rc::new(Seat::default());
            let peers = [peer(), peer(), peer()];
            let mut tasks = Vec::new();
            for peer in &peers {
                let (peer, seat) = (Arc::clone(peer), Rc::clone(&seat));
                tasks.push(tokio::task::spawn_local(async move {
                    let over = Over(peer);
                    let session = async {
                        seat.take(&over.0).await;
                        std::future::pending::<()>().await;
                    };
                    over.0.run(session).await.is_some()
                }));
            }
            for _ in 0..2 {
                while !tasks.iter().any(|t| t.is_finished()) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let done = tasks
                    .iter()
                    .position(|t| t.is_finished())
                    .expect("one ended");
                assert!(!tasks.remove(done).await.expect("no panic"));
            }
            tokio::time::sleep(FAREWELL * 2).await;
            assert!(!tasks[0].is_finished(), "the last one stays");
        });
    }
}
