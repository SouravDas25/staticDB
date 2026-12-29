//! A queue for one thread that does the work of many callers.
//!
//! Sending never waits, so threads and async code can use it alike, also while they hold a
//! lock. Callers that could send too much first ask for a place.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct Queue<T> {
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

/// Belongs to an item that is in the queue or being worked on.
pub type QueuePlace = OwnedSemaphorePermit;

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
    pub async fn place(&self) -> Option<QueuePlace> {
        Arc::clone(&self.places).acquire_owned().await.ok()
    }

    /// Gives the item back if the thread is gone. Until then, a closed queue still takes items.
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

    /// Moves everything to `out`, and waits if there is nothing. Gives `false` if the queue is closed
    /// and empty.
    pub fn receive(&self, out: &mut VecDeque<T>) -> bool {
        let is_waiting = |state: &mut State<T>| state.items.is_empty() && !state.is_closed;
        let state = self.changed.wait_while(self.state(), is_waiting);
        let mut state = state.unwrap_or_else(PoisonError::into_inner);
        let has_any = !state.items.is_empty();
        out.append(&mut state.items);
        has_any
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
    use std::time::Duration;

    #[test]
    fn items_come_in_order_and_the_end_comes_last() {
        let queue = Queue::new(1);
        let mut out = VecDeque::new();
        queue.send(1).unwrap();
        queue.close();
        queue.send(2).unwrap();
        assert!(queue.receive(&mut out));
        assert_eq!(out, [1, 2]);
        assert!(!queue.receive(&mut out));
        queue.end();
        assert_eq!(queue.send(3), Err(3));
    }

    #[test]
    fn a_waiting_thread_is_woken() {
        let queue = Queue::new(1);
        thread::scope(|scope| {
            let thread = scope.spawn(|| {
                let mut out = VecDeque::new();
                assert!(queue.receive(&mut out));
                assert!(!queue.receive(&mut out));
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
