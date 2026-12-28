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

/// Candidate identity is only a model of the manager-verified immutable
/// manifest, executable and config snapshot. No path or executable selector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    manifest: String, engine: String, source: String, config: String, revision: u32, api: u32,
}
impl Candidate {
    pub(super) fn new(manifest:&str,engine:&str,source:&str,config:&str,revision:u32,api:u32)->Option<Self> {
        let hex=|s:&str,n| s.len()==n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        (hex(manifest,64)&&hex(engine,64)&&hex(source,40)&&hex(config,64)&&revision>0&&api==1)
            .then(||Self{manifest:manifest.into(),engine:engine.into(),source:source.into(),config:config.into(),revision,api})
    }
}

#[derive(Debug)]
struct Preparation {
    generation: u64,
    until: Instant,
    parked: BTreeMap<u32, OfflineProof>,
    candidate: Option<Candidate>,
    committing: bool,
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
        if s.preparation.as_ref().is_some_and(|p| !p.committing && Instant::now() >= Self::deadline(p)) {
            s.preparation = None;
            self.changed.notify_all();
        }
    }
    pub(super) fn prepare(&self, wait: Duration) -> Option<u64> {
        self.prepare_inner(wait,None)
    }
    pub(super) fn prepare_candidate(&self, wait: Duration, candidate: Candidate) -> Option<u64> {
        self.prepare_inner(wait,Some(candidate))
    }
    fn prepare_inner(&self, wait: Duration, candidate: Option<Candidate>) -> Option<u64> {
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
            candidate, committing:false,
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
            if p.committing {
                if parked_generation!=Some(p.generation) {return None;}
                s=self.changed.wait(s).ok()?;
                continue;
            }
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
    /// atomically commit the exact verified candidate using the separate
    /// one-shot lease. Readiness itself remains only an observation.
    pub(super) fn ready(&self, generation: u64) -> bool {
        let Ok(mut s) = self.state.lock() else { return false; };
        self.expire(&mut s);
        s.preparation.as_ref().is_some_and(|p| p.generation == generation && !p.committing
            && p.parked.len() == s.workers.len()
            && s.active.is_empty() && !s.mutation_active)
    }
    pub(super) fn abort(&self, generation: u64) -> bool {
        let Ok(mut s) = self.state.lock() else { return false; };
        self.expire(&mut s);
        if !s.preparation.as_ref().is_some_and(|p| p.generation == generation && !p.committing) { return false; }
        s.preparation = None;
        self.changed.notify_all();
        true
    }
    /// Final one-shot admission under the same mutex. All slow signature,
    /// file and config checks must be complete BEFORE this call; identity is
    /// compared again against the prepared identity. There is no exec here.
    /// While the returned lease exists, workers cannot reconnect even if the
    /// earlier preparation deadline passes. A failed operation drops the
    /// lease and restores admission; do not hold it for slow work.
    pub(super) fn commit(self:&Arc<Self>,generation:u64,checked:&Candidate)->Option<CommitLease> {
        let mut s=self.state.lock().ok()?;
        self.expire(&mut s);
        if s.mutation_active || !s.active.is_empty() {return None;}
        let count=s.workers.len();
        let p=s.preparation.as_mut()?;
        if p.generation!=generation || p.committing || p.parked.len()!=count || p.candidate.as_ref()!=Some(checked) {return None;}
        p.committing=true;
        self.changed.notify_all();
        Some(CommitLease{gate:self.clone(),generation})
    }
    #[cfg(test)]
    pub(super) fn wait_ready(&self, generation: u64) -> bool {
        let Ok(mut s) = self.state.lock() else { return false; };
        loop {
            self.expire(&mut s);
            let Some(p) = s.preparation.as_ref().filter(|p| p.generation == generation)
                else { return false; };
            if p.committing {return false;}
            if p.parked.len() == s.workers.len() && s.active.is_empty() && !s.mutation_active {
                return true;
            }
            let wait = Self::deadline(p).saturating_duration_since(Instant::now());
            let Ok((next, _)) = self.changed.wait_timeout(s, wait) else { return false; };
            s = next;
        }
    }
}
pub(super) struct CommitLease{gate:Arc<Coordinator>,generation:u64}
impl Drop for CommitLease {
    fn drop(&mut self) {
        if let Ok(mut s)=self.gate.state.lock() {
            if s.preparation.as_ref().is_some_and(|p|p.committing&&p.generation==self.generation) {
                s.preparation=None;
                self.gate.changed.notify_all();
            }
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
/// A latch therefore prevents readiness once ANY bind was attempted unless
/// the separate retained-task trial proves actual drain, idle close, audio
/// and fresh explicit offline. No normal runtime activation is enabled.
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
    /// Optional trial path: after the actual attempt drained all retained
    /// transport/metadata handles, closed outer idle TLS and proved fresh
    /// explicit offline with player audio/command evidence, retire the old
    /// bind latch. Merely resetting or returning a result cannot do so.
    pub(super) fn finish_certified(&mut self, explicit_offline:Option<Instant>, clean_before_reset:bool,
                                  clean_after_reset:bool,discarded_commands:bool,idle_closed:bool) {
        if idle_closed && clean_before_reset && clean_after_reset && !discarded_commands &&
            self.tasks.drained() && explicit_offline.is_some_and(|t|OfflineProof::at(t).fresh(Instant::now())) {
            self.bind_ever_started=false;
        }
        self.finish(explicit_offline,clean_before_reset,clean_after_reset,discarded_commands);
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

#[test]
fn quiesce_trial_commit_requires_exact_candidate_and_config() {
    let gate=Coordinator::new([]);
    let candidate=Candidate::new(&"a".repeat(64),&"b".repeat(64),&"c".repeat(40),&"d".repeat(64),4,1).unwrap();
    assert!(Candidate::new("bad",&"b".repeat(64),&"c".repeat(40),&"d".repeat(64),4,1).is_none());
    let changed=Candidate::new(&"a".repeat(64),&"b".repeat(64),&"c".repeat(40),&"e".repeat(64),4,1).unwrap();
    let g=gate.prepare_candidate(MAX_PREPARE,candidate.clone()).unwrap();
    assert!(gate.ready(g));
    assert!(gate.commit(g,&changed).is_none());
    assert!(gate.commit(g+1,&candidate).is_none());
    let commit=gate.commit(g,&candidate).unwrap();
    assert!(!gate.ready(g));assert!(!gate.abort(g));
    assert!(gate.commit(g,&candidate).is_none());assert!(gate.mutation().is_none());
    drop(commit);assert!(gate.mutation().is_some());
}
#[test]
fn quiesce_trial_commit_lease_holds_worker_past_prepare_expiry() {
    use std::{sync::mpsc,thread};
    let gate=Coordinator::new([1]);
    let candidate=Candidate::new(&"a".repeat(64),&"b".repeat(64),&"c".repeat(40),&"d".repeat(64),4,1).unwrap();
    let g=gate.prepare_candidate(Duration::from_millis(600),candidate.clone()).unwrap();
    let (tx,rx)=mpsc::channel();
    let other=gate.clone();
    let w=thread::spawn(move || {let _lease=other.enter(1,Some(OfflineProof::at(Instant::now()))).unwrap();tx.send(()).unwrap();});
    assert!(gate.wait_ready(g));
    let commit=gate.commit(g,&candidate).unwrap();
    thread::sleep(Duration::from_millis(650));
    assert!(rx.try_recv().is_err());assert!(gate.mutation().is_none());
    drop(commit);rx.recv_timeout(Duration::from_secs(2)).unwrap();w.join().unwrap();
}
#[test]
fn quiesce_trial_certified_prior_bind_requires_drain_offline_and_audio() {
    use std::{sync::mpsc,thread};
    let gate=Coordinator::new([1]);
    let mut w=Worker::new(gate,1);w.started_bind();
    let (finish,wait)=mpsc::channel();
    let task=w.tasks.spawn("retained",move |_|{wait.recv().unwrap();}).unwrap();
    w.finish_certified(Some(Instant::now()),true,true,false,true);
    assert!(w.proof.is_none());
    finish.send(()).unwrap();
    let deadline=Instant::now()+Duration::from_secs(2);
    while !task.joined(){w.tasks.reap_finished();assert!(Instant::now()<deadline);thread::sleep(Duration::from_millis(5));}
    w.finish_certified(Some(Instant::now()),true,true,false,false);assert!(w.proof.is_none());
    w.finish_certified(None,true,true,false,true);assert!(w.proof.is_none());
    w.finish_certified(Some(Instant::now()),false,true,false,true);assert!(w.proof.is_none());
    w.finish_certified(Some(Instant::now()),true,true,true,true);assert!(w.proof.is_none());
    w.finish_certified(Some(Instant::now()),true,true,false,true);assert!(w.proof.is_some());
}
