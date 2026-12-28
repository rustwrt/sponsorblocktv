// SPDX-License-Identifier: GPL-3.0-or-later
//! TEST-ONLY contract model. No production entry point, socket creation,
//! descriptor modification, child process, exec, or update source selection.
//! A future implementation must obtain THIS evidence from each worker, never
//! infer it solely from the public two-state connection field.
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkerProof {
    confirmed_offline: bool,
    stream_live: bool,
    retrying_or_binding: bool,
    command_pending: bool,
    audio_owned: bool,
    audio_pending: bool,
    debug_running: bool,
}
impl WorkerProof {
    fn safe(self) -> bool {
        self.confirmed_offline && !self.stream_live && !self.retrying_or_binding
            && !self.command_pending && !self.audio_owned && !self.audio_pending
            && !self.debug_running
    }
}
#[derive(Debug, Default)]
struct Barrier {
    epoch: u64,
    workers: BTreeSet<u32>,
    parked: BTreeSet<u32>,
    preparing: bool,
    mutation_in_flight: bool,
}
impl Barrier {
    fn new(workers: impl IntoIterator<Item = u32>) -> Self {
        Self { workers: workers.into_iter().collect(), ..Self::default() }
    }
    fn begin(&mut self) -> Option<u64> {
        if self.preparing || self.mutation_in_flight { return None; }
        self.epoch = self.epoch.checked_add(1)?;
        self.preparing = true;
        self.parked.clear();
        Some(self.epoch)
    }
    fn permit_mutation(&mut self) -> bool {
        if self.preparing || self.mutation_in_flight { return false; }
        self.mutation_in_flight = true;
        true
    }
    fn finish_mutation(&mut self) { self.mutation_in_flight = false; }
    fn park(&mut self, generation: u64, worker: u32, proof: WorkerProof) -> bool {
        if !self.preparing || self.epoch != generation
            || !self.workers.contains(&worker) || !proof.safe() { return false; }
        self.parked.insert(worker)
    }
    // Once acknowledged, this worker cannot reconnect or resume work until
    // the generation is aborted. Production needs a mutex/condvar around
    // this state, with workers blocked at a private safe point.
    fn worker_may_resume(&self, worker: u32) -> bool {
        self.workers.contains(&worker) && !self.parked.contains(&worker)
    }
    fn ready(&self, generation: u64) -> bool {
        self.preparing && self.epoch == generation
            && !self.mutation_in_flight && self.parked == self.workers
    }
    fn abort(&mut self, generation: u64) -> bool {
        if !self.preparing || self.epoch != generation { return false; }
        self.preparing = false;
        self.parked.clear();
        true
    }
}
// Linux listener fstat inode and filesystem socket entry inode are distinct.
// These are conceptual identity evidence, not an inherited-FD implementation.
// Compare path metadata against the identity captured at bind, and listener
// sockaddr against the canonical private path; compare lock fstat with file.
// Lock exclusion must be established by retaining the original open file
// description, not guessed from the pathname or an arbitrary numeric FD.
#[derive(Clone, Copy, Debug)]
struct InheritanceProof {
    listener_fd: i32,
    lock_fd: i32,
    private_directory: bool,
    socket_entry_unchanged: bool,
    listener_is_unix_and_listening: bool,
    listener_name_matches: bool,
    original_lock_description: bool,
    lock_inode_matches: bool,
    lock_private_regular: bool,
    // Only these two specific descriptors can cross exec, and both must
    // return to CLOEXEC after adoption; failed exec restores old flags.
    only_expected_descriptors: bool,
}
impl InheritanceProof {
    fn valid(self) -> bool {
        self.listener_fd >= 3 && self.lock_fd >= 3
            && self.listener_fd != self.lock_fd && self.private_directory
            && self.socket_entry_unchanged && self.listener_is_unix_and_listening
            && self.listener_name_matches && self.original_lock_description
            && self.lock_inode_matches && self.lock_private_regular
            && self.only_expected_descriptors
    }
}
/// The current server's replay cache exists only in memory. Without a
/// persisted, verified ledger, an uncertain mutation is *not* retried across
/// a changed epoch. Even on the same epoch it cannot be retried after its
/// retention interval (or if the epoch/age is unknown).
pub(super) fn may_retry_mutation(old_epoch: Option<&str>, new_epoch: Option<&str>,
                                age_secs: Option<u64>) -> bool {
    matches!((old_epoch, new_epoch, age_secs),
        (Some(a), Some(b), Some(age)) if !a.is_empty() && a == b && age < 300)
}
#[test]
fn all_workers_park_before_commit_and_abort_releases() {
    let mut b = Barrier::new([1, 2]);
    let g = b.begin().unwrap();
    assert!(!b.permit_mutation());
    assert!(!b.ready(g));
    let p = WorkerProof { confirmed_offline: true, stream_live: false,
        retrying_or_binding: false, command_pending: false, audio_owned: false,
        audio_pending: false, debug_running: false };
    assert!(b.park(g, 1, p));
    assert!(!b.worker_may_resume(1));
    assert!(!b.ready(g));
    assert!(!b.park(g, 1, p));
    assert!(!b.park(g, 9, p));
    assert!(b.park(g, 2, p));
    assert!(b.ready(g));
    assert!(b.abort(g)); // timeout / aborted attempt / failed exec
    assert!(!b.ready(g));
    assert!(b.worker_may_resume(1));
    assert!(b.permit_mutation());
    assert!(b.begin().is_none());
    b.finish_mutation();
    let next = b.begin().unwrap();
    assert_ne!(next, g);
    assert!(!b.park(g, 1, p));
    assert!(!b.abort(g));
    assert!(!b.ready(next));
}
#[test]
fn unsafe_worker_states_never_acknowledge_generation() {
    let mut b = Barrier::new([1]);
    let g = b.begin().unwrap();
    let p = WorkerProof { confirmed_offline: true, stream_live: false,
        retrying_or_binding: false, command_pending: false, audio_owned: false,
        audio_pending: false, debug_running: false };
    for proof in [
        WorkerProof { confirmed_offline: false, ..p },
        WorkerProof { stream_live: true, ..p },
        WorkerProof { retrying_or_binding: true, ..p },
        WorkerProof { command_pending: true, ..p },
        WorkerProof { audio_owned: true, ..p },
        WorkerProof { audio_pending: true, ..p },
        WorkerProof { debug_running: true, ..p },
    ] {
        assert!(!b.park(g, 1, proof));
        assert!(!b.ready(g));
        assert!(b.worker_may_resume(1));
    }
    assert!(b.abort(g));
}
#[test]
fn inheritance_requires_exact_listener_lock_and_private_path_evidence() {
    let p = InheritanceProof { listener_fd: 3, lock_fd: 4,
        private_directory: true, socket_entry_unchanged: true,
        listener_is_unix_and_listening: true, listener_name_matches: true,
        original_lock_description: true, lock_inode_matches: true,
        lock_private_regular: true, only_expected_descriptors: true };
    assert!(p.valid());
    for proof in [
        InheritanceProof { listener_fd: 4, ..p },
        InheritanceProof { lock_fd: 2, ..p },
        InheritanceProof { private_directory: false, ..p },
        InheritanceProof { socket_entry_unchanged: false, ..p },
        InheritanceProof { listener_is_unix_and_listening: false, ..p },
        InheritanceProof { listener_name_matches: false, ..p },
        InheritanceProof { original_lock_description: false, ..p },
        InheritanceProof { lock_inode_matches: false, ..p },
        InheritanceProof { lock_private_regular: false, ..p },
        InheritanceProof { only_expected_descriptors: false, ..p },
    ] { assert!(!proof.valid()); }
}
#[test]
fn uncertain_mutation_replay_requires_known_same_unexpired_epoch() {
    assert!(may_retry_mutation(Some("a"), Some("a"), Some(299)));
    assert!(!may_retry_mutation(Some("a"), Some("a"), Some(300)));
    assert!(!may_retry_mutation(Some("a"), Some("b"), Some(0)));
    assert!(!may_retry_mutation(Some("a"), None, Some(0)));
    assert!(!may_retry_mutation(None, Some("a"), Some(0)));
    assert!(!may_retry_mutation(Some("a"), Some("a"), None));
    assert!(!may_retry_mutation(Some(""), Some(""), Some(0)));
}
