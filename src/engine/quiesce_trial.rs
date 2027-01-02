// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental synchronized admission/quiescence gate, compiled in engine tests
//! and the trial runtime feature. No update RPC, exec or FD work.
//! A worker parks at the Lounge boundary, not merely on a public status flag.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const MAX_PREPARE: Duration = Duration::from_secs(2);
const OFFLINE_TTL: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug)]
pub(super) struct ParkProof {
    observed: Instant,
    generation: Option<u64>,
}
impl ParkProof {
    pub(super) fn at(observed: Instant) -> Self { Self { observed, generation:None } }
    fn controlled(observed:Instant,generation:u64)->Self { Self {observed,generation:Some(generation)} }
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
    parked: BTreeMap<u32, ParkProof>,
    online_offers:BTreeSet<u32>,
    candidate: Option<Candidate>,
    committing: bool,
}
#[derive(Debug)]
struct State {
    generation: u64,
    workers: BTreeSet<u32>,
    active: BTreeSet<u32>,
    hints:BTreeSet<u32>,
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
                hints:BTreeSet::new(),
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
            online_offers:BTreeSet::new(),
            candidate, committing:false,
        });
        self.changed.notify_all();
        Some(generation)
    }
    // Scheduling hint only. The manager must still verify the candidate,
    // run prepare, and commit after actual joins. No authorization here.
    pub(super) fn ready_hint(&self)->bool{
        let Ok(mut s)=self.state.lock()else{return false;};
        self.expire(&mut s);
        !s.mutation_active && s.preparation.is_none() && s.hints.len()==s.workers.len()
    }
    fn set_hint(&self,id:u32,eligible:bool){
        let Ok(mut s)=self.state.lock()else{return;};
        if !s.workers.contains(&id){return;}
        if eligible{s.hints.insert(id);}else{s.hints.remove(&id);}
    }
    // Workers observe the exact current preparation at an ordinary session
    // boundary. Waking a retry sleeper is not proof of quiescence.
    pub(super) fn requested_generation(&self)->Option<u64>{
        let mut s=self.state.lock().ok()?;
        self.expire(&mut s);
        s.preparation.as_ref().filter(|p|!p.committing).map(|p|p.generation)
    }
    // Do not disrupt a clean online worker merely because another TV is
    // busy. Offer readiness from a live lease; only when every registered
    // worker is either parked or offering may the online workers detach.
    // An offer is never sufficient for final commit.
    fn online_offer(&self,id:u32,generation:u64,eligible:bool)->bool{
        let Ok(mut s)=self.state.lock()else{return false;};
        self.expire(&mut s);
        if !s.active.contains(&id){return false;}
        let count=s.workers.len();
        let Some(p)=s.preparation.as_mut().filter(|p|p.generation==generation&&!p.committing) else{return false;};
        if eligible{p.online_offers.insert(id);}else{p.online_offers.remove(&id);}
        eligible && p.parked.len()+p.online_offers.iter().filter(|i|!p.parked.contains_key(i)).count()==count
    }
    fn wait_retry(&self,delay:Duration){
        let Ok(mut s)=self.state.lock() else{return;};
        self.expire(&mut s);
        if s.preparation.is_none(){
            let _guard=self.changed.wait_timeout_while(s,delay,|s|s.preparation.is_none());
        }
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
    #[cfg(test)]
    pub(super) fn enter(self: &Arc<Self>, id: u32, proof: Option<ParkProof>) -> Option<NetworkLease> {
        self.enter_with_cleanup(id, proof, || {})
    }
    fn enter_with_cleanup(self: &Arc<Self>, id: u32, proof: Option<ParkProof>, cleanup: impl FnOnce()) -> Option<NetworkLease> {
        let mut s = self.state.lock().ok()?;
        if !s.workers.contains(&id) || s.active.contains(&id) { return None; }
        let mut parked_generation = None;
        let mut cleanup=Some(cleanup);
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
            let Some(proof) = proof.filter(|proof| proof.fresh(now) && proof.generation.is_none_or(|g|g==p.generation)) else {
                // Fail closed, never turn an unknown/reconnecting worker
                // into an artificial disconnected one to force readiness.
                s.preparation = None;
                self.changed.notify_all();
                continue;
            };
            // A never-bound worker may retain its verified idle HTTPS socket
            // between availability checks. Close it BEFORE publishing any park
            // proof. The preparation decision and park insertion both occur
            // under this mutex, so a prepare racing ordinary retry cannot miss
            // the close. The cleanup is only dropping local idle TLS (no
            // protocol shutdown, DNS, socket read/write or task join). Recheck
            // generation/expiry on the next iteration before claiming a park.
            if let Some(close)=cleanup.take(){
                close();
                continue;
            }
            parked_generation = Some(p.generation);
            p.online_offers.remove(&id);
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

/// Context wired at the actual Lounge attempt boundary. Prior
/// session I/O workers in r4 are detached (reader close isn't a join).
/// A latch therefore prevents readiness once ANY bind was attempted unless
/// the separate retained-task trial proves actual drain, idle close, audio
/// and fresh explicit offline. No executable replacement is enabled.
pub(super) struct Worker {
    gate: Arc<Coordinator>,
    id: u32,
    proof: Option<ParkProof>,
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
        let clean=player_clean && !self.bind_ever_started && self.tasks.drained();
        let proof=if clean {
            self.proof.take().filter(|p|p.fresh(Instant::now())).or_else(|| {
                // This is local ownership evidence, not a claim that the TV
                // is offline. No bind was attempted since the last certified
                // teardown and no retained task or audio/command exists.
                Some(ParkProof::at(Instant::now()))
            })
        } else { self.proof=None; None };
        let lease=self.gate.enter_with_cleanup(self.id, proof, || drop(super::net::take_idle()));
        self.gate.set_hint(self.id,false);
        lease
    }
    // No previous binding or outstanding transport ownership. Retaining a
    // verified idle connection is only a performance optimization, not an
    // offline assertion. The gate closes it before publishing any park proof.
    pub(super) fn can_keep_idle(&self,clean_before:bool,clean_after:bool,discarded:bool)->bool{
        !self.bind_ever_started && clean_before && clean_after && !discarded && self.tasks.drained()
    }
    // A TLS dial returns its result before its thread necessarily exits.
    // Reap completed handles before the pre-bind boundary; drained() alone
    // sees retained handles and would reject even a successful fresh TLS
    // connection. Running or poisoned tasks still prevent admission.
    pub(super) fn wait_prebind_transport(&self, wait:Duration)->bool{
        let deadline=Instant::now()+wait;
        loop {
            self.tasks.reap_finished();
            // The independently tracked read-only oEmbed task must not
            // delay Lounge transport admission or current metadata.
            if self.tasks.regular_drained(){return true;}
            if self.requested_generation().is_some() || Instant::now()>=deadline{return false;}
            std::thread::sleep(Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())));
        }
    }
    pub(super) fn requested_generation(&self)->Option<u64>{self.gate.requested_generation()}
    pub(super) fn wait_retry(&self,delay:Duration,clean:bool){
        self.gate.set_hint(self.id,clean && !self.bind_ever_started && self.tasks.drained());
        self.gate.wait_retry(delay)
    }
    pub(super) fn set_hint(&self,eligible:bool){self.gate.set_hint(self.id,eligible)}
    pub(super) fn offer_online(&self,generation:u64,eligible:bool)->bool{self.gate.online_offer(self.id,generation,eligible)}
    // All session handles must actually join, within the original prepare
    // generation. Never turn a still-running task into a proof.
    pub(super) fn drain_for(&self,generation:u64)->bool{
        loop {
            self.tasks.reap_finished();
            if self.tasks.drained(){return self.requested_generation()==Some(generation);}
            if self.requested_generation()!=Some(generation){return false;}
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    pub(super) fn finish_controlled(&mut self,generation:u64,clean_before:bool,clean_after:bool,
                                    discarded:bool,idle_closed:bool){
        self.proof=None;
        if clean_before && clean_after && !discarded && idle_closed && self.tasks.drained() &&
            self.requested_generation()==Some(generation) {
            self.bind_ever_started=false;
            self.proof=Some(ParkProof::controlled(Instant::now(),generation));
        }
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
            self.tasks.drained() && explicit_offline.is_some_and(|t|ParkProof::at(t).fresh(Instant::now())) {
            self.bind_ever_started=false;
        }
        self.finish(explicit_offline,clean_before_reset,clean_after_reset,discarded_commands);
    }
    pub(super) fn finish(&mut self, explicit_offline: Option<Instant>, clean_before_reset: bool,
                        clean_after_reset: bool, discarded_commands: bool) {
        self.proof = explicit_offline
            .filter(|_| clean_before_reset && clean_after_reset && !discarded_commands
                && !self.bind_ever_started && self.tasks.drained())
            .map(ParkProof::at);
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
            let lease = gate.enter(id, Some(ParkProof::at(Instant::now()))).unwrap();
            tx.send(id).unwrap();
            drop(lease);
        }));
    }
    assert!(gate.wait_ready(generation));
    assert!(gate.enter(1,Some(ParkProof::at(Instant::now()))).is_none()); // duplicate parked worker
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
        let _lease = g.enter(1, Some(ParkProof::at(Instant::now()))).unwrap();
        tx.send(()).unwrap();
    });
    // Missing worker #2 means never ready; expiry unblocks #1 autonomously,
    // with no other coordinator operation to trigger expiry.
    assert!(rx.recv_timeout(Duration::from_secs(1)).is_ok());
    assert!(!gate.ready(generation));
    worker.join().unwrap();
    let next = gate.prepare(MAX_PREPARE).unwrap();
    let stale = Instant::now().checked_sub(OFFLINE_TTL + Duration::from_secs(1)).unwrap();
    let _lease = gate.enter(1, Some(ParkProof::at(stale))).unwrap();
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
    let w=thread::spawn(move || {let _lease=other.enter(1,Some(ParkProof::at(Instant::now()))).unwrap();tx.send(()).unwrap();});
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

#[test]
fn handoff_online_offers_are_not_commit_and_wait_for_other_receivers(){
    let gate=Coordinator::new([1,2]);
    let a=gate.enter(1,None).unwrap();
    let b=gate.enter(2,None).unwrap();
    let generation=gate.prepare(MAX_PREPARE).unwrap();
    assert!(!gate.online_offer(1,generation,true));
    assert!(!gate.online_offer(2,generation,false));
    assert!(!gate.ready(generation));
    assert!(gate.online_offer(2,generation,true));
    assert!(gate.online_offer(1,generation,true));
    assert!(!gate.ready(generation)); // offers do not substitute actual drained leases
    assert!(!gate.online_offer(2,generation,false));
    assert!(!gate.online_offer(1,generation,true));
    drop(a);drop(b);assert!(gate.abort(generation));
}

#[test]
fn handoff_never_bound_unknown_can_park_without_claiming_offline(){
    use std::{sync::mpsc,thread};
    let gate=Coordinator::new([1]);
    let generation=gate.prepare(MAX_PREPARE).unwrap();
    let g=gate.clone();
    let (tx,rx)=mpsc::channel();
    let worker=thread::spawn(move|| {
        let mut w=Worker::new(g,1);
        let _lease=w.enter(true).unwrap();
        tx.send(()).unwrap();
    });
    assert!(gate.wait_ready(generation));
    assert!(rx.try_recv().is_err());
    assert!(gate.abort(generation));
    worker.join().unwrap();
}

#[test]
fn handoff_retry_is_woken_by_prepare_not_long_backoff(){
    use std::{sync::mpsc,thread};
    let gate=Coordinator::new([1]);let g=gate.clone();
    let (tx,rx)=mpsc::channel();
    let w=thread::spawn(move|| {
        let mut worker=Worker::new(g,1);
        worker.wait_retry(Duration::from_secs(30),true);
        let _lease=worker.enter(true).unwrap();
        tx.send(()).unwrap();
    });
    let generation=gate.prepare(MAX_PREPARE).unwrap();
    assert!(gate.wait_ready(generation));
    assert!(rx.try_recv().is_err());assert!(gate.abort(generation));
    w.join().unwrap();
}

#[test]
fn handoff_controlled_teardown_requires_actual_join_and_exact_generation(){
    use std::sync::mpsc;
    let gate=Coordinator::new([1]);let mut w=Worker::new(gate.clone(),1);
    w.started_bind();let lease=gate.enter(1,None).unwrap();
    let (tx,rx)=mpsc::channel();
    let token=w.tasks.spawn("retained-test",move |_|{rx.recv().unwrap();}).unwrap();
    let generation=gate.prepare(MAX_PREPARE).unwrap();
    w.finish_controlled(generation,true,true,false,true);
    assert!(w.bind_ever_started && w.proof.is_none());
    tx.send(()).unwrap();
    assert!(w.drain_for(generation));assert!(token.joined());
    w.finish_controlled(generation,true,true,true,true);
    assert!(w.bind_ever_started && w.proof.is_none());
    w.finish_controlled(generation,true,true,false,true);
    assert!(!w.bind_ever_started && w.proof.is_some());
    assert!(!gate.ready(generation));drop(lease);
    assert!(gate.abort(generation));
    let next=gate.prepare(MAX_PREPARE).unwrap();
    // A stale generation-bound proof cannot authorize a second generation.
    let _lease=w.enter(true).unwrap();assert!(!gate.ready(next));
}

#[test]
fn reconnect_idle_cleanup_precedes_park_and_normal_admission_keeps_idle(){
    use std::{sync::{mpsc, Arc, atomic::{AtomicBool,Ordering}},thread};
    let gate=Coordinator::new([1]);let closed=Arc::new(AtomicBool::new(false));
    let flag=closed.clone();
    let lease=gate.enter_with_cleanup(1,Some(ParkProof::at(Instant::now())),move||flag.store(true,Ordering::SeqCst)).unwrap();
    assert!(!closed.load(Ordering::SeqCst));drop(lease);
    let generation=gate.prepare(MAX_PREPARE).unwrap();
    let (close_start,close_seen)=mpsc::channel();
    let g=gate.clone();let flag=closed.clone();
    let worker=thread::spawn(move||{
        let _lease=g.enter_with_cleanup(1,Some(ParkProof::at(Instant::now())),move||{
            flag.store(true,Ordering::SeqCst);close_start.send(()).unwrap();
        }).unwrap();
    });
    assert!(gate.wait_ready(generation));assert!(closed.load(Ordering::SeqCst));
    close_seen.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(gate.abort(generation));worker.join().unwrap();
}

#[test]
fn reconnect_keeps_idle_only_without_ownership_or_retained_tasks(){
    let gate=Coordinator::new([1]);let mut worker=Worker::new(gate,1);
    assert!(worker.can_keep_idle(true,true,false));
    assert!(!worker.can_keep_idle(false,true,false));
    assert!(!worker.can_keep_idle(true,false,false));
    assert!(!worker.can_keep_idle(true,true,true));
    let (tx,rx)=std::sync::mpsc::channel();
    let token=worker.tasks.spawn("idle-retention-test",move |_|{rx.recv().unwrap();}).unwrap();
    assert!(!worker.can_keep_idle(true,true,false));
    tx.send(()).unwrap();
    let deadline=Instant::now()+Duration::from_secs(1);
    while !token.joined(){
        assert!(Instant::now()<deadline);worker.tasks.reap_finished();std::thread::yield_now();
    }
    assert!(worker.can_keep_idle(true,true,false));
    worker.started_bind();
    assert!(!worker.can_keep_idle(true,true,false));
}

#[test]
fn reconnect_prebind_joins_completed_dials_and_refuses_live_loser(){
    let gate=Coordinator::new([1]);let mut worker=Worker::new(gate,1);
    let _lease=worker.enter(true).unwrap();
    let (won,received)=std::sync::mpsc::channel();
    let winner=worker.tasks.spawn("dial-winner-fixture",move |_|won.send(()).unwrap()).unwrap();
    let (release,blocked)=std::sync::mpsc::channel();
    let loser=worker.tasks.spawn("dial-loser-fixture",move |_|blocked.recv().unwrap()).unwrap();
    received.recv_timeout(Duration::from_secs(1)).unwrap();
    // A successful dial result does not itself prove the underlying task
    // joined. The old pre-bind guard always refused this retained handle.
    assert!(!worker.tasks.drained());
    assert!(!worker.wait_prebind_transport(Duration::ZERO));
    assert!(!loser.joined());
    release.send(()).unwrap();
    assert!(worker.wait_prebind_transport(Duration::from_secs(1)));
    assert!(winner.joined() && loser.joined());
    worker.started_bind();
    assert!(!worker.can_keep_idle(true,true,false));
}

#[test]
fn reconnect_prebind_does_not_park_or_wait_through_prepare_with_live_dial(){
    let gate=Coordinator::new([1]);let mut worker=Worker::new(gate.clone(),1);
    let lease=worker.enter(true).unwrap();
    let (release,blocked)=std::sync::mpsc::channel();
    let task=worker.tasks.spawn("dial-live-fixture",move |_|blocked.recv().unwrap()).unwrap();
    let generation=gate.prepare(MAX_PREPARE).unwrap();
    assert!(!worker.wait_prebind_transport(Duration::from_secs(30)));
    assert!(!task.joined() && !gate.ready(generation));
    release.send(()).unwrap();
    assert!(gate.abort(generation));
    assert!(worker.wait_prebind_transport(Duration::from_secs(1)));
    assert!(task.joined());drop(lease);
}
