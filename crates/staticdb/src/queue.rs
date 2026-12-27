//! A queue for one thread that does the work of many callers.
//!
//! Sending never waits, so threads and async code can use it alike, also while they hold a
//! lock. Callers that could send too much first ask for a place.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) struct Queue<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
    places: Arc<Semaphore>,
}

struct State<T> {
    items: VecDeque<T>,
    is_closed: bool,
    /// Nobody will ever take anything out again.
    is_gone: bool,
}

/// What the thread gets.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Received {
    Items,
    TimedOut,
    /// It is closed and empty.
    Closed,
}

/// Belongs to an item that is in the queue or being worked on.
pub(crate) type Place = OwnedSemaphorePermit;

impl<T> Queue<T> {
    pub fn new(places: usize) -> Self {
        Self {
            state: Mutex::new(State {
                items: VecDeque::new(),
                is_closed: false,
                is_gone: false,
            }),
            changed: Condvar::new(),
            places: Arc::new(Semaphore::new(places)),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until there is room for one more. Gives `None` if the thread is gone.
    pub async fn place(&self) -> Option<Place> {
        Arc::clone(&self.places).acquire_owned().await.ok()
    }

    /// Gives the item back if the thread is gone. A closed queue still takes items, because
    /// the thread may be waiting for them to finish its work.
    pub fn send(&self, item: T) -> Result<(), T> {
        let mut state = self.state();
        if state.is_gone {
            return Err(item);
        }
        state.items.push_back(item);
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    /// Lets the thread end once the queue is empty.
    pub fn close(&self) {
        self.state().is_closed = true;
        self.changed.notify_one();
    }

    /// Moves everything to `out`, and waits if there is nothing. If the thread `can_end`, it
    /// is told when the queue is closed.
    pub fn receive(
        &self,
        out: &mut VecDeque<T>,
        patience: Option<Duration>,
        can_end: bool,
    ) -> Received {
        let end = patience.map(|patience| Instant::now() + patience);
        let mut state = self.state();
        loop {
            if !state.items.is_empty() {
                out.append(&mut state.items);
                return Received::Items;
            }
            if can_end && state.is_closed {
                return Received::Closed;
            }
            state = match end {
                None => {
                    let state = self.changed.wait(state);
                    state.unwrap_or_else(PoisonError::into_inner)
                }
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Received::TimedOut;
                    }
                    let result = self.changed.wait_timeout(state, left);
                    result.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }

    /// The thread has ended. Whoever still waits for it gets an error.
    pub fn end(&self) {
        let mut state = self.state();
        state.is_gone = true;
        let items = std::mem::take(&mut state.items);
        drop(state);
        self.places.close();
        drop(items);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn items_come_in_order_and_the_end_comes_last() {
        let queue = Queue::new(1);
        let mut out = VecDeque::new();
        let now = Some(Duration::ZERO);
        assert_eq!(queue.receive(&mut out, now, true), Received::TimedOut);
        queue.send(1).unwrap();
        queue.close();
        queue.send(2).unwrap();
        assert_eq!(queue.receive(&mut out, now, true), Received::Items);
        assert_eq!(out, [1, 2]);
        // It is closed, but the thread still waits for something.
        assert_eq!(queue.receive(&mut out, now, false), Received::TimedOut);
        assert_eq!(queue.receive(&mut out, None, true), Received::Closed);
        queue.end();
        assert_eq!(queue.send(3), Err(3));
    }

    #[test]
    fn a_waiting_thread_is_woken() {
        let queue = Queue::new(1);
        thread::scope(|scope| {
            let thread = scope.spawn(|| {
                let mut out = VecDeque::new();
                assert_eq!(queue.receive(&mut out, None, true), Received::Items);
                assert_eq!(queue.receive(&mut out, None, true), Received::Closed);
                out
            });
            thread::sleep(Duration::from_millis(20));
            queue.send('a').unwrap();
            thread::sleep(Duration::from_millis(20));
            queue.close();
            assert_eq!(thread.join().unwrap(), ['a']);
        });
    }
}
