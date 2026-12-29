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
use std::net::IpAddr;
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
            // The cut first: a login that is both due and cut would end
            // the session before it and then be dropped itself.
            biased;
            () = self.cut.notified() => None,
            ended = connection => Some(ended),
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

/// The clients that are logging in, oldest first, and where each is from.
///
/// Past [`MAX_LOGINS`] one gives way, so sockets that never speak do not
/// keep anyone out. It is the oldest from the address with the most, so
/// one host's sockets push out each other and no one else.
pub(crate) struct Logins {
    places: Arc<Semaphore>,
    waiting: Mutex<VecDeque<(Option<IpAddr>, Arc<Peer>)>>,
}

impl Logins {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            places: Arc::new(Semaphore::new(MAX_LOGINS)),
            waiting: Mutex::default(),
        })
    }

    fn waiting(
        &self,
    ) -> std::sync::MutexGuard<'_, VecDeque<(Option<IpAddr>, Arc<Peer>)>> {
        self.waiting.lock().expect("rdp: logins lock")
    }

    /// Who gives way to a client from `next`.
    fn gives_way(&self, next: Option<IpAddr>) -> Option<Arc<Peer>> {
        let waiting = self.waiting();
        let held = |from: Option<IpAddr>| {
            waiting.iter().filter(|(f, _)| *f == from).count()
                + usize::from(from == next)
        };
        let most = waiting.iter().map(|(from, _)| held(*from)).max()?;
        waiting
            .iter()
            .find(|(from, _)| held(*from) == most)
            .map(|(_, peer)| Arc::clone(peer))
    }

    /// Let `peer`, a client from `from`, in. One that gives way for it is
    /// gone before this returns.
    pub(crate) async fn enter(
        self: &Arc<Self>,
        peer: &Arc<Peer>,
        from: Option<IpAddr>,
    ) -> Place {
        let free = Arc::clone(&self.places).try_acquire_owned().ok();
        let permit = match free {
            Some(permit) => permit,
            None => {
                if let Some(other) = self.gives_way(from) {
                    other.cut.notify_one();
                }
                Arc::clone(&self.places)
                    .acquire_owned()
                    .await
                    .expect("rdp: the places are never closed")
            }
        };
        self.waiting().push_back((from, Arc::clone(peer)));
        Place {
            logins: Arc::clone(self),
            peer: Arc::clone(peer),
            _permit: permit,
        }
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
            .retain(|(_, p)| !Arc::ptr_eq(p, &self.peer));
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
pub(crate) struct Seat {
    held: tokio::sync::Mutex<Weak<Peer>>,
    /// Who waits for the one before to leave.
    turns: Semaphore,
}

impl Default for Seat {
    fn default() -> Self {
        Self {
            held: tokio::sync::Mutex::default(),
            turns: Semaphore::new(MAX_LOGINS),
        }
    }
}

impl Seat {
    /// Give the display to `peer`, once whoever had it has left. Whether
    /// someone did.
    ///
    /// `peer` keeps its `place` among those logging in until it has a
    /// turn, so clients with the right password are bounded too.
    pub(crate) async fn take(
        &self,
        peer: &Arc<Peer>,
        place: Option<Place>,
    ) -> bool {
        let _turn = self.turns.acquire().await;
        drop(place);
        let mut seat = self.held.lock().await;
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
            assert!(!seat.take(&stuck, None).await, "no one before");

            let order = Rc::new(RefCell::new(Vec::new()));
            let (theirs, ours) = (Rc::clone(&order), order);
            tokio::task::spawn_local(async move {
                let over = Over(stuck);
                let ended = over.0.run(std::future::pending::<()>()).await;
                assert!(ended.is_none());
                theirs.borrow_mut().push("gone");
            });
            assert!(seat.take(&next, None).await);
            ours.borrow_mut().push("taken");
            assert_eq!(*ours.borrow(), ["gone", "taken"]);
        });
    }

    /// The task of a connection may be polled only after both its login
    /// and its cut came. It must not end a session on its way out.
    #[test]
    fn a_connection_that_is_cut_does_nothing_more() {
        run(async {
            let peer = peer();
            peer.cut.notify_one();
            let mut ran = false;
            let ended = peer.run(async { ran = true }).await;
            assert!(ended.is_none());
            assert!(!ran);
        });
    }

    #[test]
    fn the_host_with_the_most_logins_gives_way() {
        run(async {
            let from = |n: u8| Some(IpAddr::from([192, 0, 2, n]));
            let logins = Logins::new();
            let peers = [peer(), peer(), peer(), peer(), peer(), peer()];
            let mut places = Vec::new();
            for (peer, host) in peers.iter().zip([1, 2, 2, 2]) {
                places.push(logins.enter(peer, from(host)).await);
            }
            for next in [1, 2, 3] {
                let goes = logins.gives_way(from(next));
                assert!(is(goes.as_ref(), &peers[1]), "for {next}");
            }

            // No host stands out, so the oldest goes.
            places.truncate(2);
            for (peer, host) in peers[4..].iter().zip([3, 4]) {
                places.push(logins.enter(peer, from(host)).await);
            }
            let goes = logins.gives_way(from(5));
            assert!(is(goes.as_ref(), &peers[0]));
        });
    }

    /// The client before it may be long gone.
    #[test]
    fn a_seat_no_one_holds_is_taken_at_once() {
        run(async {
            let seat = Seat::default();
            let first = peer();
            seat.take(&first, None).await;
            assert!(!seat.take(&first, None).await, "it has it already");
            drop(Over(first));
            assert!(!seat.take(&peer(), None).await);
        });
    }

    /// The one before may take a moment to leave, and a client that waits
    /// for it costs as much as one that has yet to log in.
    #[test]
    fn a_login_without_a_turn_keeps_its_place() {
        run(async {
            let seat = Rc::new(Seat::default());
            let logins = Logins::new();
            let busy = seat.held.lock().await;
            for _ in 0..=MAX_LOGINS {
                let (seat, peer) = (Rc::clone(&seat), peer());
                let place = logins.enter(&peer, None).await;
                tokio::task::spawn_local(async move {
                    seat.take(&peer, Some(place)).await;
                });
                tokio::task::yield_now().await;
            }
            assert_eq!(logins.waiting().len(), 1, "one has no turn yet");
            drop(busy);
            while !logins.waiting().is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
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
                        seat.take(&over.0, None).await;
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
