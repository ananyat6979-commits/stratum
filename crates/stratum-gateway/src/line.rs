//! The line of requests that found every worker busy.
//!
//! They wait here and not at a worker, so a worker that fails takes only the
//! requests it was working on. The oldest goes first, also when it has lost a
//! worker already and needs another one.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use tokio::sync::futures::Notified;
use tokio::sync::Notify;

#[derive(Default)]
pub struct Line {
    arrivals: AtomicU64,
    waiting: Mutex<BTreeSet<u64>>,
    moved: Notify,
}

impl Line {
    /// Number a request that arrives now. An older one has a lower number.
    pub fn arrive(&self) -> u64 {
        self.arrivals.fetch_add(1, Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        self.waiting.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Take a place by age, unless `limit` requests wait already.
    pub fn join(&self, arrival: u64, limit: usize) -> Option<Place<'_>> {
        let mut waiting = self.waiting.lock().unwrap();
        (waiting.len() < limit).then(|| {
            waiting.insert(arrival);
            Place {
                line: self,
                arrival,
            }
        })
    }

    /// Resolves once somebody has left the line after this call.
    pub fn next_move(&self) -> Notified<'_> {
        self.moved.notified()
    }
}

/// A place in the line, given up when dropped.
pub struct Place<'a> {
    line: &'a Line,
    arrival: u64,
}

impl Place<'_> {
    pub fn is_first(&self) -> bool {
        self.line.waiting.lock().unwrap().first() == Some(&self.arrival)
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.line.waiting.lock().unwrap().remove(&self.arrival);
        self.line.moved.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_oldest_goes_first_and_leaving_moves_the_line() {
        let line = Line::default();
        let [oldest, second, third] = [(); 3].map(|()| line.arrive());
        let second = line.join(second, 2).expect("the line is empty");
        assert!(second.is_first());

        let oldest = line.join(oldest, 2).expect("one waits");
        assert!(oldest.is_first() && !second.is_first());
        assert!(line.join(third, 2).is_none(), "two wait already");

        let moved = line.next_move();
        drop(oldest);
        moved.await;
        assert!(second.is_first());
        assert_eq!(line.len(), 1);
    }
}
