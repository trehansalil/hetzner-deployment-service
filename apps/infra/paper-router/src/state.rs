//! Shared state: backends, per-file edit turns, backend choice.
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{
    Mutex as AsyncMutex, OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock,
};
use tokio::time::Instant;

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One client session on one extra.
pub struct SessSlot {
    pub sid: AsyncMutex<Option<String>>,
    pub touched: Mutex<Instant>,
}

pub struct Backend {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub is_primary: bool,
    /// Send the token header to this backend.
    pub auth: bool,
    pub healthy: AtomicBool,
    pub running: AtomicUsize,
    pub waiting: AtomicUsize,
    /// Heavy calls bound to this backend: 0 or 1, its heavy slot.
    pub heavy: AtomicUsize,
    pub sessions: Mutex<HashMap<String, Arc<SessSlot>>>,
}

impl Backend {
    pub fn new(name: String, host: String, port: u16, is_primary: bool, auth: bool) -> Backend {
        Backend {
            name,
            host,
            port,
            is_primary,
            auth,
            healthy: AtomicBool::new(is_primary),
            running: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            heavy: AtomicUsize::new(0),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }

    pub fn slot(&self, key: &str) -> Arc<SessSlot> {
        let mut m = lock(&self.sessions);
        let s = m.entry(key.to_string()).or_insert_with(|| {
            Arc::new(SessSlot {
                sid: AsyncMutex::new(None),
                touched: Mutex::new(Instant::now()),
            })
        });
        *lock(&s.touched) = Instant::now();
        s.clone()
    }

    /// Forget all sessions. The caller should close the returned ones on the extra.
    pub fn clear_sessions(&self) -> Vec<Arc<SessSlot>> {
        lock(&self.sessions).drain().map(|(_, s)| s).collect()
    }

    /// Forget idle sessions. The caller should close the returned ones on the extra.
    pub fn evict_sessions(&self, ttl: Duration) -> Vec<Arc<SessSlot>> {
        let mut m = lock(&self.sessions);
        let mut gone = Vec::new();
        m.retain(|_, s| {
            let keep = Arc::strong_count(s) > 1 || lock(&s.touched).elapsed() < ttl;
            if !keep {
                gone.push(s.clone());
            }
            keep
        });
        gone
    }
}

/// Counts running/waiting for one call. Drop undoes it, also on cancellation.
pub struct LoadGuard {
    b: Arc<Backend>,
    heavy: bool,
    running: bool,
}

impl LoadGuard {
    pub fn waiting(b: &Arc<Backend>, heavy: bool) -> LoadGuard {
        b.waiting.fetch_add(1, Ordering::Relaxed);
        if heavy {
            b.heavy.fetch_add(1, Ordering::Relaxed);
        }
        LoadGuard {
            b: b.clone(),
            heavy,
            running: false,
        }
    }

    pub fn start(&mut self) {
        if !self.running {
            self.b.waiting.fetch_sub(1, Ordering::Relaxed);
            self.b.running.fetch_add(1, Ordering::Relaxed);
            self.running = true;
        }
    }
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        if self.running {
            self.b.running.fetch_sub(1, Ordering::Relaxed);
        } else {
            self.b.waiting.fetch_sub(1, Ordering::Relaxed);
        }
        if self.heavy {
            self.b.heavy.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Pick the healthy backend with the lowest load. Index 0 is the primary and
/// always a candidate. Ties go to the primary, or to a random tied backend.
pub fn choose(loads: &[usize], healthy: &[bool], rnd: u64, random_ties: bool) -> usize {
    let mut best = usize::MAX;
    let mut cands: Vec<usize> = Vec::new();
    for (i, l) in loads.iter().enumerate() {
        if i != 0 && !healthy.get(i).copied().unwrap_or(false) {
            continue;
        }
        if *l < best {
            best = *l;
            cands.clear();
        }
        if *l == best {
            cands.push(i);
        }
    }
    if random_ties && cands.len() > 1 {
        cands[(rnd % cands.len() as u64) as usize]
    } else {
        cands[0]
    }
}

/// What an edit must exclude while it runs: the listed files, or everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lock {
    pub files: BTreeSet<String>,
    /// The file is unknown: exclude every other edit on every copy.
    pub global: bool,
}

impl Lock {
    pub fn file(f: &str) -> Lock {
        Lock {
            files: BTreeSet::from([f.to_string()]),
            global: false,
        }
    }

    pub fn global() -> Lock {
        Lock {
            files: BTreeSet::new(),
            global: true,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.global && self.files.is_empty()
    }
}

struct FileState {
    /// Sequence numbers of registered edits (queued or running).
    pending: BTreeSet<u64>,
    last_end: Option<Instant>,
    lock: Arc<AsyncMutex<()>>,
}

#[derive(Default)]
struct Inner {
    seq: u64,
    files: HashMap<String, FileState>,
    /// Registered edits of unknown file.
    g_pending: BTreeSet<u64>,
    g_last_end: Option<Instant>,
    /// Every registered edit.
    any_pending: BTreeSet<u64>,
    /// Edits of more than one file. They run on the primary as one call.
    batches: BTreeSet<u64>,
    /// Ended edits that only keep their file closed. They are not work in progress.
    held: BTreeSet<u64>,
    any_last_end: Option<Instant>,
}

pub struct Files {
    inner: Mutex<Inner>,
    /// Named edits hold it shared, an edit of unknown file holds it exclusive.
    global: Arc<RwLock<()>>,
}

impl Default for Files {
    fn default() -> Files {
        Files {
            inner: Mutex::new(Inner::default()),
            global: Arc::new(RwLock::new(())),
        }
    }
}

/// Marks an edit as registered (queued or running). Dropping it marks the end time.
/// The edit task owns it, so a client that disconnects cannot end it early.
pub struct EditGuard {
    files: Arc<Files>,
    seq: u64,
    lock: Lock,
}

impl Drop for EditGuard {
    fn drop(&mut self) {
        let now = Instant::now();
        let mut m = lock(&self.files.inner);
        m.any_pending.remove(&self.seq);
        m.held.remove(&self.seq);
        m.batches.remove(&self.seq);
        m.any_last_end = Some(now);
        if self.lock.global {
            m.g_pending.remove(&self.seq);
            m.g_last_end = Some(now);
        } else {
            for f in &self.lock.files {
                if let Some(s) = m.files.get_mut(f) {
                    s.pending.remove(&self.seq);
                    s.last_end = Some(now);
                }
            }
        }
    }
}

impl EditGuard {
    /// The edit ended; the registration stays only to keep the file closed.
    pub fn hold(&self) {
        lock(&self.files.inner).held.insert(self.seq);
    }
}

/// The right to run an edit: shared or exclusive global, plus the file locks in sorted order.
pub struct Turn {
    _read: Option<OwnedRwLockReadGuard<()>>,
    _write: Option<OwnedRwLockWriteGuard<()>>,
    _files: Vec<OwnedMutexGuard<()>>,
}

/// Keeps a turn (and maybe the edit registration) for a while after the call ended,
/// also when the task panics. Dropping it starts the wait, the turn is released later.
pub struct Hold {
    turn: Option<Turn>,
    edit: Option<EditGuard>,
    dur: Duration,
}

impl Hold {
    pub fn new(turn: Option<Turn>, dur: Duration) -> Hold {
        Hold {
            turn,
            edit: None,
            dur,
        }
    }

    /// Keep the registration too, for `dur` (quarantine after an unsafe failure).
    pub fn extend(&mut self, edit: EditGuard, dur: Duration) {
        edit.hold();
        self.edit = Some(edit);
        self.dur = dur;
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.dur.is_zero() || (self.turn.is_none() && self.edit.is_none()) {
            return;
        }
        let (t, e, d) = (self.turn.take(), self.edit.take(), self.dur);
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                tokio::time::sleep(d).await;
                drop(t);
                drop(e);
            });
        }
    }
}

impl Files {
    /// Register an edit now, before it waits for its turn. Heavy calls that arrive later
    /// wait for it.
    pub fn register(self: &Arc<Self>, lk: &Lock) -> EditGuard {
        let mut m = lock(&self.inner);
        let seq = m.seq;
        m.seq += 1;
        m.any_pending.insert(seq);
        if lk.global {
            m.g_pending.insert(seq);
        } else {
            if lk.files.len() > 1 {
                m.batches.insert(seq);
            }
            for f in &lk.files {
                m.files
                    .entry(f.clone())
                    .or_insert_with(|| FileState {
                        pending: BTreeSet::new(),
                        last_end: None,
                        lock: Arc::new(AsyncMutex::new(())),
                    })
                    .pending
                    .insert(seq);
            }
        }
        EditGuard {
            files: self.clone(),
            seq,
            lock: lk.clone(),
        }
    }

    pub fn edit_begin(self: &Arc<Self>, fid: &str) -> EditGuard {
        self.register(&Lock::file(fid))
    }

    /// Distinct files with a one-file edit queued or running, plus one for each edit of
    /// several files. Edits of unknown file count as one together.
    pub fn edit_demand(&self) -> usize {
        let m = lock(&self.inner);
        let live = |x: &u64| !m.held.contains(x);
        let files = m
            .files
            .values()
            .filter(|f| f.pending.iter().any(|x| live(x) && !m.batches.contains(x)))
            .count();
        let batches = m.batches.iter().filter(|x| live(x)).count();
        files + batches + usize::from(m.g_pending.iter().any(live))
    }

    /// Edits registered from now on do not hold back a heavy call that calls this first.
    pub fn mark(&self) -> u64 {
        lock(&self.inner).seq
    }

    /// One turn per edit (mode all). Files are taken in sorted order, so two batches
    /// cannot wait for each other. An edit of unknown file takes everything.
    pub async fn turn(&self, lk: &Lock) -> Turn {
        if lk.global {
            return Turn {
                _read: None,
                _write: Some(self.global.clone().write_owned().await),
                _files: Vec::new(),
            };
        }
        let read = self.global.clone().read_owned().await;
        let mut guards = Vec::new();
        for f in &lk.files {
            let l = {
                let mut m = lock(&self.inner);
                m.files
                    .entry(f.clone())
                    .or_insert_with(|| FileState {
                        pending: BTreeSet::new(),
                        last_end: None,
                        lock: Arc::new(AsyncMutex::new(())),
                    })
                    .lock
                    .clone()
            };
            guards.push(l.lock_owned().await);
        }
        Turn {
            _read: Some(read),
            _write: None,
            _files: guards,
        }
    }

    pub async fn gate(&self, fid: &str, settle: Duration, max: Duration) -> bool {
        self.gate_from(Some(fid), self.mark(), settle, max).await
    }

    /// Wait until no edit registered before `cutoff` is left on the file (or on any file
    /// when `fid` is None, or of unknown file) and `settle` passed since the last one
    /// ended. Returns false if `max` passed first.
    pub async fn gate_from(
        &self,
        fid: Option<&str>,
        cutoff: u64,
        settle: Duration,
        max: Duration,
    ) -> bool {
        let deadline = Instant::now() + max;
        loop {
            let wait = {
                let m = lock(&self.inner);
                let before = |s: &BTreeSet<u64>| s.first().is_some_and(|x| *x < cutoff);
                let (busy, last) = match fid {
                    None => (before(&m.any_pending), m.any_last_end),
                    Some(f) => {
                        let fs = m.files.get(f);
                        let busy = before(&m.g_pending) || fs.is_some_and(|s| before(&s.pending));
                        (busy, fs.and_then(|s| s.last_end).max(m.g_last_end))
                    }
                };
                if busy {
                    Duration::from_millis(5)
                } else {
                    match last {
                        Some(t) if t.elapsed() < settle => settle - t.elapsed(),
                        _ => return true,
                    }
                }
            };
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::time::sleep(wait.min(deadline - now).max(Duration::from_millis(1))).await;
        }
    }

    /// Drop idle entries: nothing registered, nobody holds the turn, quiet for `ttl`.
    pub fn evict(&self, ttl: Duration) -> usize {
        let mut m = lock(&self.inner);
        let before = m.files.len();
        m.files.retain(|_, f| {
            !f.pending.is_empty()
                || Arc::strong_count(&f.lock) > 1
                || f.last_end.is_some_and(|t| t.elapsed() < ttl)
        });
        before - m.files.len()
    }

    pub fn len(&self) -> usize {
        lock(&self.inner).files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_prefers_low_load_and_primary_on_tie() {
        assert_eq!(choose(&[0, 0, 0], &[true, true, true], 7, false), 0);
        assert_eq!(choose(&[2, 1, 3], &[true, true, true], 7, false), 1);
        assert_eq!(choose(&[1, 1, 0], &[true, true, true], 7, false), 2);
    }

    #[test]
    fn choose_skips_unhealthy() {
        assert_eq!(choose(&[5, 0, 0], &[true, false, false], 1, false), 0);
        assert_eq!(choose(&[5, 0, 1], &[true, false, true], 1, false), 2);
    }

    #[test]
    fn choose_random_ties() {
        let l = [0, 0, 0];
        let h = [true, true, true];
        let seen: std::collections::HashSet<usize> =
            (0..3).map(|r| choose(&l, &h, r, true)).collect();
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn load_guard_counts_and_undoes() {
        let b = Arc::new(Backend::new("primary".into(), "h".into(), 1, true, false));
        {
            let mut g = LoadGuard::waiting(&b, true);
            assert_eq!(b.waiting.load(Ordering::Relaxed), 1);
            assert_eq!(b.heavy.load(Ordering::Relaxed), 1);
            g.start();
            assert_eq!(b.waiting.load(Ordering::Relaxed), 0);
            assert_eq!(b.running.load(Ordering::Relaxed), 1);
        }
        assert_eq!(b.running.load(Ordering::Relaxed), 0);
        assert_eq!(b.heavy.load(Ordering::Relaxed), 0);
        let g = LoadGuard::waiting(&b, false);
        drop(g);
        assert_eq!(b.waiting.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn demand_counts_files_with_queued_or_running_edits() {
        let f = Arc::new(Files::default());
        assert_eq!(f.edit_demand(), 0);
        let running = f.register(&Lock::file("a"));
        let turn = f.turn(&Lock::file("a")).await;
        let queued = f.register(&Lock::file("a")); // waits for its turn
        let other = f.register(&Lock::file("b"));
        assert_eq!(f.edit_demand(), 2);
        let g1 = f.register(&Lock::global());
        let g2 = f.register(&Lock::global());
        assert_eq!(f.edit_demand(), 3);
        drop((g1, g2, other, queued));
        assert_eq!(f.edit_demand(), 1);
        // quarantine is not demand
        let mut hold = Hold::new(Some(turn), Duration::from_secs(1));
        hold.extend(running, Duration::from_secs(5));
        assert_eq!(f.edit_demand(), 0);
        drop(hold);
    }

    #[test]
    fn a_batch_of_several_files_is_one_unit_of_demand() {
        let f = Arc::new(Files::default());
        let lk = Lock {
            files: ["a", "b", "c"].map(String::from).into(),
            global: false,
        };
        let first = f.register(&lk);
        assert_eq!(f.edit_demand(), 1);
        let second = f.register(&lk);
        let single = f.register(&Lock::file("a"));
        assert_eq!(f.edit_demand(), 3);
        drop((first, second));
        assert_eq!(f.edit_demand(), 1);
        drop(single);
        assert_eq!(f.edit_demand(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn gate_free_file_passes_at_once() {
        let f = Arc::new(Files::default());
        let t = Instant::now();
        assert!(
            f.gate("a", Duration::from_millis(100), Duration::from_secs(5))
                .await
        );
        assert!(t.elapsed() < Duration::from_millis(10));
    }

    #[tokio::test(start_paused = true)]
    async fn gate_waits_for_running_edit_then_settle() {
        let f = Arc::new(Files::default());
        let g = f.edit_begin("a");
        let f2 = f.clone();
        let h = tokio::spawn(async move {
            let t = Instant::now();
            let ok = f2
                .gate("a", Duration::from_millis(100), Duration::from_secs(5))
                .await;
            (ok, t.elapsed())
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(g); // edit ends at ~300 ms
        let (ok, el) = h.await.unwrap();
        assert!(ok);
        assert!(el >= Duration::from_millis(400), "waited {el:?}");
        assert!(el < Duration::from_millis(450), "waited {el:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn gate_other_file_not_blocked() {
        let f = Arc::new(Files::default());
        let _g = f.edit_begin("a");
        assert!(
            f.gate("b", Duration::from_millis(100), Duration::from_secs(1))
                .await
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gate_times_out_on_stuck_edit() {
        let f = Arc::new(Files::default());
        let _g = f.edit_begin("a");
        let t = Instant::now();
        assert!(
            !f.gate("a", Duration::from_millis(100), Duration::from_secs(1))
                .await
        );
        assert!(t.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn guard_held_by_task_survives_dropped_waiter() {
        // The edit task owns the guard. Dropping the task that waits for it (the
        // client future) must not end the edit.
        let f = Arc::new(Files::default());
        let g = f.edit_begin("a");
        let task = tokio::spawn(async move {
            let _g = g;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let waiter = tokio::spawn(async move {
            let _ = task.await;
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        waiter.abort(); // client went away
        tokio::time::sleep(Duration::from_millis(500)).await;
        // still running at 1 s
        assert!(
            !f.gate("a", Duration::from_millis(100), Duration::from_millis(200))
                .await
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            f.gate("a", Duration::from_millis(100), Duration::from_secs(1))
                .await
        );
    }

    #[tokio::test(start_paused = true)]
    async fn turns_are_exclusive_per_file() {
        let f = Arc::new(Files::default());
        let t1 = f.turn(&Lock::file("a")).await;
        let f2 = f.clone();
        let h = tokio::spawn(async move {
            let _t = f2.turn(&Lock::file("a")).await;
            Instant::now()
        });
        let other = f.turn(&Lock::file("b")).await; // other file is free
        drop(other);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!h.is_finished());
        let start = Instant::now();
        drop(t1);
        let at = h.await.unwrap();
        assert!(at >= start);
    }

    #[tokio::test(start_paused = true)]
    async fn eviction_keeps_busy_and_recent() {
        let f = Arc::new(Files::default());
        let g = f.edit_begin("busy");
        drop(f.edit_begin("recent"));
        drop(f.edit_begin("old"));
        tokio::time::sleep(Duration::from_secs(100)).await;
        drop(f.edit_begin("recent"));
        let held = f.turn(&Lock::file("held")).await;
        assert_eq!(f.evict(Duration::from_secs(60)), 1); // only "old"
        assert_eq!(f.len(), 3);
        drop(g);
        drop(held);
        tokio::time::sleep(Duration::from_secs(100)).await;
        assert_eq!(f.evict(Duration::from_secs(60)), 3); // everything idle and quiet now
        assert_eq!(f.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn session_eviction() {
        let b = Backend::new("extra0".into(), "h".into(), 1, false, true);
        let keep = b.slot("keep");
        let _ = b.slot("drop");
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(b.evict_sessions(Duration::from_secs(5)).len(), 1);
        drop(keep);
        assert_eq!(b.evict_sessions(Duration::from_secs(5)).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn global_turn_excludes_file_turns_and_back() {
        let f = Arc::new(Files::default());
        let g = f.turn(&Lock::global()).await;
        let r = tokio::time::timeout(Duration::from_millis(50), f.turn(&Lock::file("a"))).await;
        assert!(r.is_err(), "a file turn ran during a global turn");
        drop(g);
        let a = f.turn(&Lock::file("a")).await;
        let r = tokio::time::timeout(Duration::from_millis(50), f.turn(&Lock::global())).await;
        assert!(r.is_err(), "a global turn ran during a file turn");
        drop(a);
    }

    #[tokio::test(start_paused = true)]
    async fn batch_turns_are_taken_in_sorted_order() {
        let f = Arc::new(Files::default());
        let mut l1 = Lock::file("b");
        l1.files.insert("a".into());
        let mut l2 = Lock::file("a");
        l2.files.insert("b".into());
        // both cover a and b; neither may deadlock
        let (l1, l2) = (Arc::new(l1), Arc::new(l2));
        let run = |l: Arc<Lock>, f: Arc<Files>| async move {
            let t = f.turn(&l).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            drop(t);
        };
        let both = async { tokio::join!(run(l1.clone(), f.clone()), run(l2.clone(), f.clone())) };
        assert!(tokio::time::timeout(Duration::from_secs(5), both)
            .await
            .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn gate_sees_queued_edits_but_not_later_ones() {
        let f = Arc::new(Files::default());
        let running = f.turn(&Lock::file("a")).await;
        let _queued = f.register(&Lock::file("a")); // waits behind the running one
        let cutoff = f.mark();
        let _later = f.register(&Lock::file("a"));
        let f2 = f.clone();
        let h = tokio::spawn(async move {
            f2.gate_from(Some("a"), cutoff, Duration::ZERO, Duration::from_secs(3))
                .await
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!h.is_finished(), "gate must wait for the queued edit");
        drop(_queued);
        drop(running);
        tokio::time::sleep(Duration::from_millis(10)).await;
        // the later edit is still pending but registered after the cutoff
        assert!(h.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn hold_keeps_the_turn_for_the_wait() {
        let f = Arc::new(Files::default());
        let t = f.turn(&Lock::file("a")).await;
        let h = Hold::new(Some(t), Duration::from_secs(2));
        drop(h);
        let r = tokio::time::timeout(Duration::from_secs(1), f.turn(&Lock::file("a"))).await;
        assert!(r.is_err());
        let r = tokio::time::timeout(Duration::from_secs(2), f.turn(&Lock::file("a"))).await;
        assert!(r.is_ok());
    }
}
