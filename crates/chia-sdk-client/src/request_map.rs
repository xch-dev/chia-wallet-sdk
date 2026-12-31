use std::{collections::HashMap, sync::Arc, time::Duration};

use chia_protocol::Message;
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, oneshot, watch},
    time::{Instant, timeout},
};

/// How many requests there can be at once. Ids are below this, since the protocol leaves the upper
/// half of the range to the side that accepted the connection.
pub(crate) const MAX_REQUESTS: u16 = 1 << 15;

/// How old an abandoned request has to be before its id can be reused without a reply.
const LATE_REPLY_WINDOW: Duration = Duration::from_mins(10);

/// How often to look for an abandoned request to replace while every id is taken.
const RECLAIM_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(crate) struct Request {
    sender: oneshot::Sender<Message>,
    created_at: Instant,
    _permit: OwnedSemaphorePermit,
}

impl Request {
    pub(crate) fn send(self, message: Message) {
        self.sender.send(message).ok();
    }

    fn is_reclaimable(&self, now: Instant) -> bool {
        self.sender.is_closed() && now.duration_since(self.created_at) >= LATE_REPLY_WINDOW
    }
}

/// The requests that haven't been replied to yet, by id.
///
/// A request that nobody is waiting for anymore is abandoned, but the peer can still reply to it.
/// Its id stays reserved until then, so that the reply isn't mistaken for the reply to another
/// request, or for one that was never requested.
///
/// If the peer never replies, the id is only reused once there are no others left and the request
/// is older than [`LATE_REPLY_WINDOW`]. This limits how many abandoned requests there can be.
#[derive(Debug)]
pub(crate) struct RequestMap {
    state: Mutex<State>,
    closed: watch::Sender<bool>,
    /// Held while waiting for a permit, so that only one request at a time looks for an id to reclaim.
    turn: Mutex<()>,
    /// Has a permit for each id.
    semaphore: Arc<Semaphore>,
}

#[derive(Debug, Default)]
struct State {
    items: HashMap<u16, Request>,
    /// Ids are assigned in order, so that each one goes unused for as long as possible.
    next_id: u16,
}

impl RequestMap {
    pub(crate) fn new() -> Self {
        Self {
            closed: watch::Sender::new(false),
            state: Mutex::new(State::default()),
            turn: Mutex::new(()),
            semaphore: Arc::new(Semaphore::new(MAX_REQUESTS as usize)),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    pub(crate) async fn closed(&self) {
        self.closed
            .subscribe()
            .wait_for(|closed| *closed)
            .await
            .ok();
    }

    pub(crate) async fn close(&self) {
        let mut state = self.state.lock().await;
        self.closed.send_replace(true);
        state.items.clear();
    }

    /// Waits until there's an id left for a request, and returns a permit to [`insert`](Self::insert)
    /// it. If every id is taken, this waits until a request is replied to, or an abandoned one can be
    /// replaced.
    pub(crate) async fn reserve(&self) -> OwnedSemaphorePermit {
        let _turn = self.turn.lock().await;

        loop {
            if let Ok(permit) = self.semaphore.clone().try_acquire_owned() {
                return permit;
            }

            if self.reclaim_oldest().await {
                continue;
            }

            let permit = self.semaphore.clone().acquire_owned();
            if let Ok(permit) = timeout(RECLAIM_INTERVAL, permit).await {
                return permit.expect("semaphore closed");
            }
        }
    }

    /// Assigns an id to a request.
    pub(crate) async fn insert(
        &self,
        permit: OwnedSemaphorePermit,
        sender: oneshot::Sender<Message>,
    ) -> Option<u16> {
        let mut state = self.state.lock().await;
        if self.is_closed() {
            return None;
        }

        // Every other request holds a permit as well, so there's an id left for this one.
        let mut id = state.next_id;
        while state.items.contains_key(&id) {
            id = id_after(id);
        }
        state.next_id = id_after(id);

        state.items.insert(
            id,
            Request {
                sender,
                created_at: Instant::now(),
                _permit: permit,
            },
        );
        Some(id)
    }

    pub(crate) async fn remove(&self, id: u16) -> Option<Request> {
        self.state.lock().await.items.remove(&id)
    }

    #[cfg(test)]
    pub(crate) async fn len(&self) -> usize {
        self.state.lock().await.items.len()
    }

    /// Frees the id of the oldest abandoned request, if it's old enough. The others stay reserved,
    /// since their replies could still arrive. Returns whether an id was freed.
    async fn reclaim_oldest(&self) -> bool {
        let mut state = self.state.lock().await;
        let now = Instant::now();

        let oldest = state
            .items
            .iter()
            .filter(|(_, request)| request.is_reclaimable(now))
            .min_by_key(|(_, request)| request.created_at)
            .map(|(id, _)| *id);

        oldest.is_some_and(|id| state.items.remove(&id).is_some())
    }
}

fn id_after(id: u16) -> u16 {
    (id + 1) % MAX_REQUESTS
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use tokio::{sync::oneshot::error::TryRecvError, time::advance};

    use super::*;

    /// Makes a request, and returns its id with the receiver for its reply.
    async fn insert(requests: &RequestMap) -> (u16, oneshot::Receiver<Message>) {
        let (sender, receiver) = oneshot::channel();
        let permit = requests.reserve().await;
        (requests.insert(permit, sender).await.unwrap(), receiver)
    }

    /// Makes as many requests as there can be at once, the first few of them a second apart.
    async fn fill(requests: &RequestMap) -> Vec<oneshot::Receiver<Message>> {
        let mut receivers = Vec::with_capacity(MAX_REQUESTS as usize);
        for expected in 0..MAX_REQUESTS {
            let (id, receiver) = insert(requests).await;
            assert_eq!(id, expected);
            receivers.push(receiver);
            if expected < 5 {
                advance(Duration::from_secs(1)).await;
            }
        }
        receivers
    }

    #[tokio::test(start_paused = true)]
    async fn test_abandoned_id_is_reserved_until_reply() {
        let requests = RequestMap::new();
        let (abandoned, _) = insert(&requests).await;

        // Its age doesn't matter while other ids are free, even after going through all of them.
        advance(LATE_REPLY_WINDOW * 2).await;
        for _ in 0..MAX_REQUESTS {
            let (id, _) = insert(&requests).await;
            assert_ne!(id, abandoned);
            assert!(id < 1 << 15);
            assert!(requests.remove(id).await.is_some());
        }

        assert!(requests.remove(abandoned).await.is_some());
        assert!(requests.remove(abandoned).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_oldest_abandoned_id_is_reused_when_none_are_left() {
        let requests = RequestMap::new();
        let start = Instant::now();
        let mut receivers = fill(&requests).await;

        // The first request is the oldest, but it's still waiting for a reply.
        let mut waiting = receivers.remove(0);
        drop(receivers);

        // Request 1 was made after a second, so a reply to it could still arrive until then.
        let reusable = start + Duration::from_secs(1) + LATE_REPLY_WINDOW;
        let almost = reusable - RECLAIM_INTERVAL * 3;
        advance(almost - Instant::now()).await;
        let (id, _) = insert(&requests).await;
        assert_eq!(id, 1);
        assert!(Instant::now() >= reusable);
        assert!(Instant::now() <= reusable + RECLAIM_INTERVAL);

        assert_eq!(waiting.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test(start_paused = true)]
    async fn test_abandoned_ids_are_reused_one_at_a_time() {
        let requests = RequestMap::new();
        drop(fill(&requests).await);
        advance(LATE_REPLY_WINDOW).await;

        // They're all old enough, so there's no delay, but only the oldest are replaced.
        let start = Instant::now();
        for expected in 0..3 {
            let (id, _) = insert(&requests).await;
            assert_eq!(id, expected);
            assert_eq!(requests.len().await, MAX_REQUESTS as usize);
        }
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn test_ids_are_not_reused_while_waiting_for_replies() {
        let requests = RequestMap::new();
        let _receivers = fill(&requests).await;
        advance(LATE_REPLY_WINDOW * 2).await;

        let mut next = pin!(insert(&requests));
        assert!(timeout(RECLAIM_INTERVAL * 3, next.as_mut()).await.is_err());

        // A reply makes room for the request that's waiting, without a delay.
        let replied = Instant::now();
        assert!(requests.remove(7).await.is_some());
        let (id, _) = next.await;
        assert_eq!(id, 7);
        assert_eq!(Instant::now(), replied);
    }
}
