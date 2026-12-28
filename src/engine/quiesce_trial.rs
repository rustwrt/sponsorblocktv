// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental synchronized admission/quiescence gate, compiled only in
//! engine unit tests. No runtime endpoint, update selection, exec or FD work.
//! A worker parks at the Lounge boundary, not merely on a public status flag.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const MAX_PREPARE: Duration = Duration::from_secs(2);
const OFFLINE_TTL: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug)]
pub(super) struct OfflineProof {
    observed: Instant,
}
impl OfflineProof {
    pub(super) fn at(observed: Instant) -> Self { Self { observed } }
    fn expires(self) -> Instant { self.observed + OFFLINE_TTL }
    fn fresh(self, now: Instant) -> bool { now >= self.observed && now < self.expires() }
}

#[derive(Debug)]
struct Preparation {
    generation: u64,
    until: Instant,
    parked: BTreeMap<u32, OfflineProof>,
}
#[derive(Debug)]
struct State {
    generation: u64,
    workers: BTreeSet<u32>,
    active: BTreeSet<u32>,
    mutation_active: bool,
    preparation: Option<Preparation>,
}
pub(super) struct Coordinator {
    state: Mutex<State>,
    changed: Condvar,
}
impl Coordinator {
    pub(super) fn new(workers: impl IntoIterator<Item = u32>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                generation: 0,
                workers: workers.into_iter().collect(),
                active: BTreeSet::new(),
                mutation_active: false,
                preparation: None,
            }),
            changed: Condvar::new(),
        })
    }
    /// All wait paths use the shortest remaining proof/prepare deadline.
    /// An expired proof aborts the whole generation, never makes it ready.
    fn deadline(p: &Preparation) -> Instant {
        p.parked.values().map(|proof| proof.expires())
            .fold(p.until, |a,b| a.min(b))
    }
    fn expire(&self, s: &mut State) {
        if s.preparation.as_ref().is_some_and(|p| Instant::now() >= Self::deadline(p)) {
            s.preparation = None;
            self.changed.notify_all();
        }
    }
    pub(super) fn prepare(&self, wait: Duration) -> Option<u64> {
        if wait.is_zero() || wait > MAX_PREPARE { return None; }
        let mut s = self.state.lock().ok()?;
        self.expire(&mut s);
        if s.preparation.is_some() || s.mutation_active { return None; }
        s.generation = s.generation.checked_add(1)?;
        let generation = s.generation;
        s.preparation = Some(Preparation {
            generation,
            until: Instant::now() + wait,
            parked: BTreeMap::new(),
        });
        self.changed.notify_all();
        Some(generation)
    }
    /// Mutation admission and network admission share the same mutex.
    /// Hold the mutation lease until the command enqueue or policy save AND
    /// pending-state update have completed. No mutation can enter once the
    /// prepare gate is closed; no waiting request is replayed on abort.
    pub(super) fn mutation(self: &Arc<Self>) -> Option<MutationLease> {
        let mut s = self.state.lock().ok()?;
        self.expire(&mut s);
        if s.preparation.is_some() || s.mutation_active { return None; }
        s.mutation_active = true;
        Some(MutationLease(Arc::clone(self)))
    }
    /// Called by a worker before starting auth/availability/bind/session,
    /// after the previous network lease and retry cleanup were finished.
    /// If there is no fresh proof of safe offline state, cancel the prepare
    /// and resume the existing worker rather than stalling vital restores.
    /// A parked worker remains blocked until abort/expiry; it cannot race a
    /// reconnect against a coordinator's readiness observation.
    pub(super) fn enter(self: &Arc<Self>, id: u32, proof: Option<OfflineProof>) -> Option<NetworkLease> {
        let mut s = self.state.lock().ok()?;
        if !s.workers.contains(&id) || s.active.contains(&id) { return None; }
        let mut parked_generation = None;
        loop {
            self.expire(&mut s);
            let Some(p) = s.preparation.as_mut() else {
                s.active.insert(id);
                self.changed.notify_all();
                return Some(NetworkLease { gate: Arc::clone(self), id });
            };
            // Reject duplicate admission while another instance of this
            // worker is parked. A worker released from an older generation
            // must perform a new attempt, not acknowledge a newer prepare.
            if parked_generation.is_none() && p.parked.contains_key(&id) { return None; }
            if parked_generation.is_some_and(|old| old != p.generation) {
                s.preparation = None;
                self.changed.notify_all();
                continue;
            }
            let now = Instant::now();
            let Some(proof) = proof.filter(|proof| proof.fresh(now)) else {
                // Fail closed, never turn an unknown/reconnecting worker
                // into an artificial disconnected one to force readiness.
                s.preparation = None;
                self.changed.notify_all();
                continue;
            };
            parked_generation = Some(p.generation);
            p.parked.insert(id, proof);
            let until = Self::deadline(p);
            self.changed.notify_all();
            let left = until.saturating_duration_since(now);
            s = self.changed.wait_timeout(s, left).ok()?.0;
        }
    }
    /// True only for this generation with every registered worker actually
    /// parked, no network leases and no mutation lease. Caller must still
    /// atomically commit authorization in a future implementation; this
    /// fixture has no commit operation, so readiness is just an observation.
    pub(super) fn ready(&self, generation: u64) -> bool {
        let Ok(mut s) = self.state.lock() else { return false; };
        self.expire(&mut s);
        s.preparation.as_ref().is_some_and(|p| p.generation == generation
            && p.parked.len() == s.workers.len()
            && s.active.is_empty() && !s.mutation_active)
    }
    pub(super) fn abort(&self, generation: u64) -> bool {
        let Ok(mut s) = self.state.lock() else { return false; };
        self.expire(&mut s);
        if !s.preparation.as_ref().is_some_and(|p| p.generation == generation) { return false; }
        s.preparation = None;
        self.changed.notify_all();
        true
    }
    #[cfg(test)]
    pub(super) fn wait_ready(&self, generation: u64) -> bool {
        let Ok(mut s) = self.state.lock() else { return false; };
        loop {
            self.expire(&mut s);
            let Some(p) = s.preparation.as_ref().filter(|p| p.generation == generation)
                else { return false; };
            if p.parked.len() == s.workers.len() && s.active.is_empty() && !s.mutation_active {
                return true;
            }
            let wait = Self::deadline(p).saturating_duration_since(Instant::now());
            let Ok((next, _)) = self.changed.wait_timeout(s, wait) else { return false; };
            s = next;
        }
    }
}
pub(super) struct MutationLease(Arc<Coordinator>);
impl Drop for MutationLease {
    fn drop(&mut self) {
        if let Ok(mut s) = self.0.state.lock() {
            s.mutation_active = false;
            self.0.changed.notify_all();
        } // poisoned state remains unavailable
    }
}
pub(super) struct NetworkLease {
    gate: Arc<Coordinator>,
    id: u32,
}
impl Drop for NetworkLease {
    fn drop(&mut self) {
        if let Ok(mut s) = self.gate.state.lock() {
            s.active.remove(&self.id);
            self.gate.changed.notify_all();
        }
    }
}

/// Test-only context wired at the real Lounge attempt boundary. Prior
/// session I/O workers in r4 are detached (reader close isn't a join).
/// A latch therefore prevents readiness once ANY bind was attempted, even
/// if a later negative availability sample arrives. Future join/drain
/// proof can remove this conservative limitation without weakening safety.
pub(super) struct Worker {
    gate: Arc<Coordinator>,
    id: u32,
    proof: Option<OfflineProof>,
    bind_ever_started: bool,
    pub(super) tasks: Arc<super::teardown_trial::TaskGroup>,
}
impl Worker {
    pub(super) fn new(gate: Arc<Coordinator>, id: u32) -> Self {
        Self { gate, id, proof: None, bind_ever_started: false, tasks: super::teardown_trial::TaskGroup::new(8) }
    }
    pub(super) fn enter(&mut self, player_clean: bool) -> Option<NetworkLease> {
        // Consume the previous observation on entry into a real attempt;
        // it can never authorize subsequent prepare generations.
        self.tasks.reap_finished();
        let proof = self.proof.take().filter(|_| player_clean && !self.bind_ever_started && self.tasks.drained());
        self.gate.enter(self.id, proof)
    }
    pub(super) fn started_bind(&mut self) {
        self.bind_ever_started = true;
        self.proof = None;
    }
    pub(super) fn finish(&mut self, explicit_offline: Option<Instant>, clean_before_reset: bool,
                        clean_after_reset: bool, discarded_commands: bool) {
        self.proof = explicit_offline
            .filter(|_| clean_before_reset && clean_after_reset && !discarded_commands
                && !self.bind_ever_started && self.tasks.drained())
            .map(OfflineProof::at);
    }
}

#[test]
fn quiesce_trial_ready_requires_all_workers_and_abort_resumes_same_worker() {
    use std::{sync::mpsc, thread};
    let gate = Coordinator::new([1, 2]);
    let generation = gate.prepare(MAX_PREPARE).unwrap();
    assert!(!gate.ready(generation));
    assert!(gate.mutation().is_none());
    let (tx, rx) = mpsc::channel();
    let mut joins = Vec::new();
    for id in [1, 2] {
        let gate = Arc::clone(&gate);
        let tx = tx.clone();
        joins.push(thread::spawn(move || {
            let lease = gate.enter(id, Some(OfflineProof::at(Instant::now()))).unwrap();
            tx.send(id).unwrap();
            drop(lease);
        }));
    }
    assert!(gate.wait_ready(generation));
    assert!(gate.enter(1,Some(OfflineProof::at(Instant::now()))).is_none()); // duplicate parked worker
    assert!(rx.try_recv().is_err()); // neither worker could begin a new attempt
    assert!(!gate.abort(generation + 1));
    assert!(gate.abort(generation));
    for j in joins { j.join().unwrap(); }
    let mut resumed = [rx.recv().unwrap(), rx.recv().unwrap()];
    resumed.sort();
    assert_eq!(resumed, [1, 2]);
    assert!(gate.mutation().is_some());
    assert!(!gate.ready(generation));
}

#[test]
fn quiesce_trial_active_attempt_and_unsafe_boundary_abort() {
    let gate = Coordinator::new([1]);
    let lease = gate.enter(1, None).unwrap();
    let generation = gate.prepare(MAX_PREPARE).unwrap();
    assert!(!gate.ready(generation)); // already admitted I/O must not be interrupted
    assert!(gate.enter(1, None).is_none()); // cannot duplicate a worker attempt
    drop(lease);
    let resumed = gate.enter(1, None).unwrap();
    assert!(!gate.ready(generation)); // transient reconnect aborts, not park
    assert!(!gate.abort(generation));
    drop(resumed);
}

#[test]
fn quiesce_trial_timeout_releases_parked_worker_and_stale_proof_aborts() {
    use std::{sync::mpsc, thread};
    let gate = Coordinator::new([1, 2]);
    let generation = gate.prepare(Duration::from_millis(150)).unwrap();
    let (tx, rx) = mpsc::channel();
    let g = Arc::clone(&gate);
    let worker = thread::spawn(move || {
        let _lease = g.enter(1, Some(OfflineProof::at(Instant::now()))).unwrap();
        tx.send(()).unwrap();
    });
    // Missing worker #2 means never ready; expiry unblocks #1 autonomously,
    // with no other coordinator operation to trigger expiry.
    assert!(rx.recv_timeout(Duration::from_secs(1)).is_ok());
    assert!(!gate.ready(generation));
    worker.join().unwrap();
    let next = gate.prepare(MAX_PREPARE).unwrap();
    let stale = Instant::now().checked_sub(OFFLINE_TTL + Duration::from_secs(1)).unwrap();
    let _lease = gate.enter(1, Some(OfflineProof::at(stale))).unwrap();
    assert!(!gate.ready(next));
}

#[test]
fn quiesce_trial_mutation_lease_blocks_prepare_until_state_update_finishes() {
    let gate = Coordinator::new([1]);
    let mutation = gate.mutation().unwrap();
    assert!(gate.prepare(MAX_PREPARE).is_none());
    assert!(gate.mutation().is_none());
    drop(mutation);
    let generation = gate.prepare(MAX_PREPARE).unwrap();
    assert!(gate.mutation().is_none());
    assert!(gate.abort(generation));
    assert!(gate.mutation().is_some());
}

#[test]
fn quiesce_trial_worker_proof_consumption_and_transport_latch() {
    let gate = Coordinator::new([1]);
    let mut worker = Worker::new(Arc::clone(&gate), 1);
    let t = Instant::now();
    for (pre, post, discarded) in [(false, true, false), (true, false, false), (true, true, true)] {
        worker.finish(Some(t), pre, post, discarded);
        assert!(worker.proof.is_none());
    }
    worker.finish(Some(t), true, true, false);
    assert!(worker.proof.is_some());
    let lease = worker.enter(true).unwrap();
    assert!(worker.proof.is_none()); // observation belongs to previous attempt
    worker.started_bind(); // join proof unavailable in r4
    drop(lease);
    worker.finish(Some(Instant::now()), true, true, false);
    assert!(worker.proof.is_none());
}
