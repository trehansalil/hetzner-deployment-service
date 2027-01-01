//! The router's own FIFO for heavy calls. Each backend has one heavy slot, as its shim
//! does. A call is bound to a backend only when a slot is free, so a backlog moves to a
//! copy that becomes ready later.
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::state::{lock, Backend, LoadGuard};

/// Which backends a waiting call may use now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct May {
    pub primary: bool,
    pub extra: bool,
}

struct Waiter {
    may: May,
    tx: oneshot::Sender<Slot>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    waiting: BTreeMap<u64, Waiter>,
}

pub struct HeavyQueue {
    /// Index 0 is the primary.
    backends: Vec<Arc<Backend>>,
    inner: Mutex<Inner>,
}

/// The heavy slot of one backend. Dropping it frees the slot and dispatches the next call.
pub struct Slot {
    pub backend: Arc<Backend>,
    load: Option<LoadGuard>,
    queue: Arc<HeavyQueue>,
}

impl Slot {
    /// Give the slot up and queue the same call again in one step, so a newer call cannot
    /// get ahead of it in between.
    pub fn requeue(mut self, seq: u64, may: May) -> Waiting {
        let (tx, rx) = oneshot::channel();
        let queue = self.queue.clone();
        {
            let mut q = lock(&queue.inner);
            q.waiting.insert(seq, Waiter { may, tx });
            drop(self.load.take());
        }
        // Dropping the emptied slot dispatches.
        drop(self);
        Waiting { seq, queue, rx }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        drop(self.load.take());
        self.queue.pump();
    }
}

/// A place in the queue. Dropping it (the client went away) gives the place up.
pub struct Waiting {
    seq: u64,
    queue: Arc<HeavyQueue>,
    pub rx: oneshot::Receiver<Slot>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        // The waiter is dropped after the lock is released.
        let gone = lock(&self.queue.inner).waiting.remove(&self.seq);
        drop(gone);
    }
}

impl HeavyQueue {
    pub fn new(backends: Vec<Arc<Backend>>) -> Arc<HeavyQueue> {
        Arc::new(HeavyQueue {
            backends,
            inner: Mutex::new(Inner::default()),
        })
    }

    /// The order of a call. It keeps it when it has to queue again.
    pub fn ticket(&self) -> u64 {
        let mut q = lock(&self.inner);
        q.next += 1;
        q.next
    }

    /// Tickets given out so far.
    pub fn issued(&self) -> u64 {
        lock(&self.inner).next
    }

    pub fn enqueue(self: &Arc<Self>, seq: u64, may: May) -> Waiting {
        let (tx, rx) = oneshot::channel();
        lock(&self.inner).waiting.insert(seq, Waiter { may, tx });
        let w = Waiting {
            seq,
            queue: self.clone(),
            rx,
        };
        self.pump();
        w
    }

    /// Change what a waiting call may use.
    pub fn allow(self: &Arc<Self>, seq: u64, may: May) {
        if let Some(w) = lock(&self.inner).waiting.get_mut(&seq) {
            w.may = may;
        }
        self.pump();
    }

    pub fn queued(&self) -> usize {
        lock(&self.inner).waiting.len()
    }

    /// Queued plus running heavy calls.
    pub fn in_flight(&self) -> usize {
        let q = lock(&self.inner);
        q.waiting.len()
            + self
                .backends
                .iter()
                .map(|b| b.heavy.load(Ordering::Relaxed))
                .sum::<usize>()
    }

    /// Give every free slot of a healthy backend to the oldest call that may use it.
    pub fn pump(self: &Arc<Self>) {
        let mut out = Vec::new();
        {
            let mut q = lock(&self.inner);
            for (i, b) in self.backends.iter().enumerate() {
                if (i != 0 && !b.is_healthy()) || b.heavy.load(Ordering::Relaxed) > 0 {
                    continue;
                }
                let next = q
                    .waiting
                    .iter()
                    .find(|(_, w)| if i == 0 { w.may.primary } else { w.may.extra })
                    .map(|(s, _)| *s);
                if let Some(w) = next.and_then(|s| q.waiting.remove(&s)) {
                    let mut load = LoadGuard::waiting(b, true);
                    load.start();
                    let slot = Slot {
                        backend: b.clone(),
                        load: Some(load),
                        queue: self.clone(),
                    };
                    out.push((w.tx, slot));
                }
            }
        }
        // Sent without the lock: a slot that cannot be delivered is freed by its drop.
        for (tx, slot) in out {
            let _ = tx.send(slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY: May = May {
        primary: true,
        extra: true,
    };

    fn backends() -> Vec<Arc<Backend>> {
        vec![
            Arc::new(Backend::new("primary".into(), "h".into(), 1, true, false)),
            Arc::new(Backend::new("extra0".into(), "h".into(), 2, false, true)),
        ]
    }

    #[test]
    fn backlog_moves_to_a_backend_that_becomes_healthy() {
        let b = backends();
        let q = HeavyQueue::new(b.clone());
        let mut a = q.enqueue(q.ticket(), ANY);
        let mut c = q.enqueue(q.ticket(), ANY);
        let mut d = q.enqueue(q.ticket(), ANY);
        let sa = a.rx.try_recv().expect("primary is free");
        assert_eq!(sa.backend.name, "primary");
        assert!(c.rx.try_recv().is_err());
        assert_eq!(q.in_flight(), 3);
        b[1].healthy.store(true, Ordering::Relaxed);
        q.pump();
        let sc = c.rx.try_recv().expect("the oldest moves to the new copy");
        assert_eq!(sc.backend.name, "extra0");
        assert!(d.rx.try_recv().is_err());
        drop(sa);
        assert_eq!(d.rx.try_recv().unwrap().backend.name, "primary");
    }

    #[test]
    fn a_requeued_call_stays_ahead_of_newer_calls() {
        let b = backends();
        b[1].healthy.store(true, Ordering::Relaxed);
        let q = HeavyQueue::new(b.clone());
        let mut other = q.enqueue(q.ticket(), ANY);
        let old = q.ticket();
        let mut a = q.enqueue(old, ANY);
        let mut newer = q.enqueue(q.ticket(), ANY);
        let on_primary = other.rx.try_recv().unwrap();
        let on_extra = a.rx.try_recv().unwrap();
        assert_eq!(on_extra.backend.name, "extra0");
        // the extra fails
        b[1].healthy.store(false, Ordering::Relaxed);
        let only_primary = May {
            primary: true,
            extra: false,
        };
        let mut again = on_extra.requeue(old, only_primary);
        assert_eq!(q.in_flight(), 3, "counted once");
        drop(on_primary);
        assert_eq!(again.rx.try_recv().unwrap().backend.name, "primary");
        assert!(newer.rx.try_recv().is_ok(), "then the newer one");
    }

    #[test]
    fn abandoned_calls_give_up_their_place_and_slot() {
        let q = HeavyQueue::new(backends());
        let a = q.enqueue(q.ticket(), ANY); // holds the slot without having read it
        let b = q.enqueue(q.ticket(), ANY);
        let mut c = q.enqueue(q.ticket(), ANY);
        drop(b); // cancelled while queued
        drop(a); // cancelled after the slot was sent
        assert!(c.rx.try_recv().is_ok());
        assert_eq!(q.queued(), 0);
        assert_eq!(q.in_flight(), 0);
    }

    #[test]
    fn a_call_that_may_not_run_yet_is_skipped_and_keeps_its_place() {
        let q = HeavyQueue::new(backends());
        let none = May {
            primary: false,
            extra: false,
        };
        let first = q.ticket();
        let mut a = q.enqueue(first, none);
        let mut b = q.enqueue(q.ticket(), ANY);
        let mut c = q.enqueue(q.ticket(), ANY);
        let sb = b.rx.try_recv().expect("b runs while a waits for an edit");
        q.allow(first, ANY);
        drop(sb);
        let _sa = a.rx.try_recv().expect("a is still ahead of c");
        assert!(c.rx.try_recv().is_err());
    }
}
