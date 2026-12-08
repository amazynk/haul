use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{mpsc, oneshot, watch};

use crate::{AddRequest, Added, Command, Snapshot};

/// A direct link offered to the desktop for review before the user queues it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewLink {
    pub request: AddRequest,
    /// File size in bytes when the sender knows it.
    pub size: Option<u64>,
}

pub const MAX_REVIEW_LINKS: usize = 1000;
type ReviewInbox = OnceLock<Mutex<VecDeque<Vec<ReviewLink>>>>;

/// The host went away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("engine host closed")
    }
}

impl std::error::Error for Closed {}

/// In-process link between a host and any number of clients.
pub fn channel() -> (Client, Server) {
    let (commands, rx) = mpsc::unbounded_channel();
    let (tx, snapshot) = watch::channel(Snapshot::default());
    let published = Arc::new(AtomicBool::new(false));
    (
        Client { commands, snapshot, published: Arc::clone(&published), reviews: Arc::default() },
        Server { commands: rx, snapshot: tx, published },
    )
}

/// Cheap to clone; one per UI window, tray, etc.
#[derive(Debug, Clone)]
pub struct Client {
    // Browser headers live only in this desktop inbox until the user confirms or cancels.
    reviews: Arc<ReviewInbox>,
    commands: mpsc::UnboundedSender<(Command, Option<Answer>)>,
    snapshot: watch::Receiver<Snapshot>,
    /// The host has published a snapshot (until then `latest` is an empty default).
    published: Arc<AtomicBool>,
}

impl Client {
    pub fn enable_reviews(&self) {
        self.reviews.get_or_init(Mutex::default);
    }

    pub fn offer_review(&self, links: Vec<ReviewLink>) -> Result<(), &'static str> {
        if links.is_empty() || links.len() > MAX_REVIEW_LINKS {
            return Err("Select between 1 and 1,000 links to review.");
        }
        let inbox = self.reviews.get().ok_or("Open Haul's desktop app to review these links.")?;
        let mut pending = inbox.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.len() >= 8 {
            return Err("Finish a pending link review in Haul and try again.");
        }
        pending.push_back(links);
        Ok(())
    }

    /// Takes the next selection in arrival order. Used only by the main window.
    pub fn take_review(&self) -> Option<Vec<ReviewLink>> {
        self.reviews.get()?.lock().unwrap_or_else(PoisonError::into_inner).pop_front()
    }

    /// The library is available for queries, including after a cold start.
    pub fn has_snapshot(&self) -> bool {
        self.published.load(Ordering::Acquire)
    }

    /// Waits until the host has published its first snapshot, so `latest` is the real state
    /// and not the empty one the channel starts with.
    pub async fn ready(&mut self) -> Result<(), Closed> {
        while !self.has_snapshot() {
            self.snapshot.changed().await.map_err(|_| Closed)?;
        }
        Ok(())
    }

    pub fn send(&self, command: Command) -> Result<(), Closed> {
        self.commands.send((command, None)).map_err(|_| Closed)
    }

    /// Adds a download and says what came of it: the new task, or the one already in the list
    /// for that link. The snapshot published with the change is in place when this returns.
    pub async fn add(&self, request: AddRequest) -> Result<Added, Closed> {
        let (tx, rx) = oneshot::channel();
        self.commands.send((Command::Add(request), Some(Answer(tx)))).map_err(|_| Closed)?;
        rx.await.map_err(|_| Closed)
    }

    /// The latest snapshot, marking it seen.
    pub fn latest(&mut self) -> Snapshot {
        self.snapshot.borrow_and_update().clone()
    }

    /// Looks at the newest snapshot without marking it seen.
    pub fn peek<R>(&self, f: impl FnOnce(&Snapshot) -> R) -> R {
        f(&self.snapshot.borrow())
    }

    /// Waits until the snapshot differs from the last one seen.
    pub async fn changed(&mut self) -> Result<(), Closed> {
        self.snapshot.changed().await.map_err(|_| Closed)
    }

    /// Whether a snapshot arrived that `latest` hasn't returned yet.
    pub fn has_changed(&self) -> bool {
        self.snapshot.has_changed().unwrap_or(false)
    }
}

/// Where the outcome of a [`Client::add`] goes; answer it after publishing the snapshot that
/// shows it.
#[derive(Debug)]
pub struct Answer(oneshot::Sender<Added>);

impl Answer {
    pub fn send(self, added: Added) {
        let _ = self.0.send(added);
    }
}

/// The host's end.
#[derive(Debug)]
pub struct Server {
    commands: mpsc::UnboundedReceiver<(Command, Option<Answer>)>,
    snapshot: watch::Sender<Snapshot>,
    published: Arc<AtomicBool>,
}

impl Server {
    /// Next command; `None` once every client is gone.
    pub async fn recv(&mut self) -> Option<Command> {
        self.commands.recv().await.map(|(command, _)| command)
    }

    /// Next command with where its outcome goes, when the client asked for one
    /// ([`Client::add`]); `None` once every client is gone.
    pub async fn recv_answerable(&mut self) -> Option<(Command, Option<Answer>)> {
        self.commands.recv().await
    }

    pub fn try_recv(&mut self) -> Option<Command> {
        self.commands.try_recv().ok().map(|(command, _)| command)
    }

    pub fn publish(&self, snapshot: Snapshot) {
        self.published.store(true, Ordering::Release);
        self.snapshot.send_replace(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Totals;

    #[test]
    fn link_reviews_need_a_desktop_and_preserve_separate_selections() {
        let (client, mut server) = channel();
        let batch = |n| {
            vec![ReviewLink {
                request: AddRequest {
                    url: format!("https://files.example.org/{n}.pdf"),
                    ..Default::default()
                },
                size: None,
            }]
        };
        assert!(client.offer_review(batch(0)).is_err());
        client.enable_reviews();
        for n in 0..8 {
            client.offer_review(batch(n)).unwrap();
        }
        assert!(client.offer_review(batch(8)).is_err());
        for n in 0..8 {
            assert_eq!(client.take_review(), Some(batch(n)));
        }
        assert!(client.take_review().is_none());
        assert!(server.try_recv().is_none());
    }

    #[tokio::test]
    async fn round_trip() {
        let (mut client, mut server) = channel();
        client.send(Command::PauseAll).unwrap();
        assert_eq!(server.recv().await, Some(Command::PauseAll));

        let snap = Snapshot { tasks: vec![], totals: Totals { active: 2, ..Totals::default() } };
        server.publish(snap.clone());
        client.changed().await.unwrap();
        assert_eq!(client.latest(), snap);
        assert!(!client.has_changed());

        drop(server);
        assert_eq!(client.send(Command::ResumeAll), Err(Closed));
        assert_eq!(client.changed().await, Err(Closed));
    }
}
