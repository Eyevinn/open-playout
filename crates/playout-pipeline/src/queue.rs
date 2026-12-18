//! Small bounded blocking queue used between clip decoder threads and the playout engine.
//! The producer blocks when full (back-pressure into the decoder); the consumer polls.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

struct State<T> {
    items: VecDeque<T>,
    /// Producer signalled end of stream.
    eos: bool,
    /// Consumer dropped the clip; producers must stop.
    aborted: bool,
}

pub struct BoundedQueue<T> {
    state: Mutex<State<T>>,
    cv: Condvar,
    cap: usize,
}

impl<T> BoundedQueue<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(State {
                items: VecDeque::new(),
                eos: false,
                aborted: false,
            }),
            cv: Condvar::new(),
            cap: cap.max(1),
        }
    }

    /// Blocks while full. Returns false if the queue was aborted.
    pub fn push(&self, item: T) -> bool {
        let mut st = self.state.lock().unwrap();
        while st.items.len() >= self.cap && !st.aborted {
            st = self
                .cv
                .wait_timeout(st, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        if st.aborted {
            return false;
        }
        st.items.push_back(item);
        true
    }

    pub fn pop(&self) -> Option<T> {
        let mut st = self.state.lock().unwrap();
        let it = st.items.pop_front();
        if it.is_some() {
            self.cv.notify_all();
        }
        it
    }

    /// True when a producer would block: no more data can be buffered ahead.
    pub fn is_full(&self) -> bool {
        self.state.lock().unwrap().items.len() >= self.cap
    }

    pub fn len(&self) -> usize {
        self.state.lock().unwrap().items.len()
    }

    /// Drops everything queued (live re-anchor).
    pub fn clear(&self) {
        self.state.lock().unwrap().items.clear();
        self.cv.notify_all();
    }

    pub fn close(&self) {
        self.state.lock().unwrap().eos = true;
    }

    pub fn abort(&self) {
        let mut st = self.state.lock().unwrap();
        st.aborted = true;
        st.items.clear();
        self.cv.notify_all();
    }

    /// Producer finished (EOS seen), regardless of queued items.
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().eos
    }

    /// Producer finished and everything has been consumed.
    pub fn is_drained(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.eos && st.items.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn backpressure_and_drain() {
        let q = Arc::new(BoundedQueue::new(2));
        let q2 = q.clone();
        let t = std::thread::spawn(move || {
            for i in 0..5 {
                assert!(q2.push(i));
            }
            q2.close();
        });
        let mut got = vec![];
        while !q.is_drained() {
            if let Some(v) = q.pop() {
                got.push(v);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        t.join().unwrap();
        assert_eq!(got, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn abort_unblocks_producer() {
        let q = Arc::new(BoundedQueue::new(1));
        assert!(q.push(1));
        let q2 = q.clone();
        let t = std::thread::spawn(move || q2.push(2));
        std::thread::sleep(Duration::from_millis(50));
        q.abort();
        assert!(!t.join().unwrap());
    }
}
