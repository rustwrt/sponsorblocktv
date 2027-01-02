// SPDX-License-Identifier: GPL-3.0-or-later
//! Test-only retained task ownership. No exec, socket creation, or production
//! activation. Completion means actual join, not a result, timeout or epoch.
use std::io;
use std::sync::{Arc, Condvar, Mutex, atomic::{AtomicBool,Ordering}, mpsc::{SyncSender, TrySendError}};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Default)]
struct CancelState { stopped: bool, in_flight: usize, joined: bool }
#[derive(Clone, Default)]
pub(super) struct Cancel(Arc<(Mutex<CancelState>, Condvar)>);

pub(super) struct JobPermit(Cancel);
impl Drop for JobPermit {
    fn drop(&mut self) {
        let (lock, changed)=&*self.0.0;
        let mut state=lock.lock().unwrap();
        state.in_flight-=1;
        changed.notify_all();
    }
}
impl Cancel {
    pub(super) fn stop(&self) {
        let (lock, changed)=&*self.0;
        lock.lock().unwrap().stopped=true;
        changed.notify_all();
    }
    pub(super) fn stopped(&self) -> bool { self.0.0.lock().unwrap().stopped }
    pub(super) fn joined(&self) -> bool { self.0.0.lock().unwrap().joined }
    fn mark_joined(&self) { self.0.0.lock().unwrap().joined=true; }
    // After dequeue: cancellation and admission serialize. An admitted write
    // may already have reached the receiver and is never replayed.
    pub(super) fn admit(&self) -> Option<JobPermit> {
        let mut state=self.0.0.lock().unwrap();
        if state.stopped { return None; }
        state.in_flight+=1;
        Some(JobPermit(self.clone()))
    }
    pub(super) fn send<T>(&self, to: &SyncSender<T>, mut value: T) -> Result<(),T> {
        let (lock, changed)=&*self.0;
        let mut state=lock.lock().unwrap();
        loop {
            if state.stopped { return Err(value); }
            match to.try_send(value) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(v)) => return Err(v),
                Err(TrySendError::Full(v)) => value=v,
            }
            // Receiver free space is not coupled to this condition variable.
            // A limited wait avoids hot spinning but cancellation wakes it now.
            state=changed.wait_timeout(state,Duration::from_millis(5)).unwrap().0;
        }
    }
}

struct Task { token: Cancel, handle: JoinHandle<()> }
// The opportunistic oEmbed task has one separate global transient slot.
// A cloned lease stays with the worker as well as the retained handle.
static DISPLAY_EXTRA:AtomicBool=AtomicBool::new(false);
struct ExtraPermit;
impl Drop for ExtraPermit{fn drop(&mut self){DISPLAY_EXTRA.store(false,Ordering::Release);}}
struct ExtraTask{task:Task,_permit:Arc<ExtraPermit>}
#[derive(Default)]
struct State { reserved: Vec<Cancel>, joining: usize, tasks: Vec<Task>, poisoned: bool, write_serial: u64,
    extra_reserved:Option<Cancel>,extra_task:Option<ExtraTask>,extra_joining:bool }
pub(super) struct TaskGroup { limit: usize, state: Mutex<State> }

impl TaskGroup {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self { limit, state: Mutex::new(State::default()) })
    }
    pub(super) fn spawn(
        &self, name: &str, run: impl FnOnce(Cancel) + Send + 'static,
    ) -> io::Result<Cancel> {
        self.spawn_bounded(name,0,run)
    }
    /// Optional display work must leave headroom for normal reader/writer
    /// and urgent Lounge reconnect helpers. Check and reserve under the
    /// same mutex, never a separate racy availability observation.
    pub(super) fn spawn_optional(
        &self,name:&str,headroom:usize,run:impl FnOnce(Cancel)+Send+'static,
    )->io::Result<Cancel>{self.spawn_bounded(name,headroom,run)}
    fn spawn_bounded(
        &self,name:&str,headroom:usize,run:impl FnOnce(Cancel)+Send+'static,
    )->io::Result<Cancel>{
        // Reserve before spawning so neither pending nor retained tasks can
        // exceed the per-worker cap. This trial refuses rather than detaches.
        let token=Cancel::default();
        {
            let mut s=self.state.lock().unwrap();
            if s.poisoned || s.reserved.len()+s.joining+s.tasks.len()>=self.limit.saturating_sub(headroom) {
                return Err(io::Error::new(io::ErrorKind::WouldBlock,"trial task capacity"));
            }
            s.reserved.push(token.clone());
        }
        let child=token.clone();
        let result=thread::Builder::new().name(name.into()).spawn(move || run(child));
        let mut s=self.state.lock().unwrap();
        s.reserved.retain(|t| !Arc::ptr_eq(&t.0,&token.0));
        match result {
            Ok(handle) => {
                s.tasks.push(Task{token:token.clone(),handle});
                Ok(token)
            }
            Err(e) => Err(e),
        }
    }
    // A single read-only display task cannot consume the regular cap or
    // foreground headroom. Never wait for capacity or retry admission.
    pub(super) fn spawn_extra_display(&self,run:impl FnOnce(Cancel)+Send+'static)->io::Result<Cancel>{
        let token=Cancel::default();
        let permit={
            let mut s=self.state.lock().unwrap();
            if s.poisoned||s.extra_reserved.is_some()||s.extra_task.is_some()||s.extra_joining||
                s.reserved.len()+s.joining+s.tasks.len()>=self.limit.saturating_sub(4)||
                DISPLAY_EXTRA.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err(){
                return Err(io::Error::new(io::ErrorKind::WouldBlock,"optional display capacity"));
            }
            s.extra_reserved=Some(token.clone());Arc::new(ExtraPermit)
        };
        let child=token.clone();let worker_permit=permit.clone();
        let result=thread::Builder::new().name("title-upnext".into()).spawn(move ||{
            let _permit=worker_permit;run(child)
        });
        let mut s=self.state.lock().unwrap();s.extra_reserved=None;
        match result{
            Ok(handle)=>{s.extra_task=Some(ExtraTask{task:Task{token:token.clone(),handle},_permit:permit});Ok(token)}
            Err(e)=>Err(e)
        }
    }
    pub(super) fn stop_all(&self) {
        let tokens:Vec<_>={
            let s=self.state.lock().unwrap();
            s.tasks.iter().map(|t|t.token.clone()).chain(s.reserved.iter().cloned())
                .chain(s.extra_reserved.iter().cloned()).chain(s.extra_task.iter().map(|t|t.task.token.clone())).collect()
        };
        for token in tokens { token.stop(); }
    }
    // Call at outer worker boundary, never while holding Player/Coordinator
    // locks or in a bounded prepare request. is_finished selects a candidate;
    // proof is only awarded after join has actually returned.
    pub(super) fn reap_finished(&self) {
        let mut completed=Vec::new();
        let extra={
            let mut s=self.state.lock().unwrap();
            if s.extra_task.as_ref().is_some_and(|t|t.task.handle.is_finished()){
                s.extra_joining=true;s.extra_task.take()
            }else{None}
        };
        {
            let mut s=self.state.lock().unwrap();
            let mut i=0;
            while i<s.tasks.len() {
                if s.tasks[i].handle.is_finished() {
                    completed.push(s.tasks.swap_remove(i));
                    s.joining+=1;
                } else { i+=1; }
            }
        }
        for task in completed {
            let failed=task.handle.join().is_err();
            task.token.mark_joined();
            let mut s=self.state.lock().unwrap();
            s.joining-=1;
            s.poisoned|=failed;
        }
        if let Some(extra)=extra{
            // A read-only optional display task cannot poison normal actor
            // admission; join still precedes releasing its global permit.
            let _=extra.task.handle.join();
            extra.task.token.mark_joined();
            self.state.lock().unwrap().extra_joining=false;
            drop(extra._permit);
        }
    }
    // Monotonic admission evidence; even a canceled or failed admitted
    // request invalidates a prior audio sample. It never proves delivery.
    pub(super) fn note_write(&self) {
        let mut s=self.state.lock().unwrap();
        match s.write_serial.checked_add(1) { Some(n)=>s.write_serial=n, None=>s.poisoned=true }
    }
    pub(super) fn write_serial(&self) -> Option<u64> {
        let s=self.state.lock().unwrap();
        (!s.poisoned).then_some(s.write_serial)
    }
    pub(super) fn regular_drained(&self)->bool{
        let s=self.state.lock().unwrap();
        s.reserved.is_empty()&&s.joining==0&&s.tasks.is_empty()&&!s.poisoned
    }
    pub(super) fn drained(&self) -> bool {
        let s=self.state.lock().unwrap();
        s.reserved.is_empty() && s.joining==0 && s.tasks.is_empty() && !s.poisoned
            &&s.extra_reserved.is_none()&&s.extra_task.is_none()&&!s.extra_joining
    }
}
/// Every exit of the real optional test session cancels writer and retired
/// reader tasks. The Worker continues to own them until they are joined.
pub(super) struct SessionStop(pub(super) Arc<TaskGroup>);
impl Drop for SessionStop { fn drop(&mut self) { self.0.stop_all(); } }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;
    fn until(mut p: impl FnMut()->bool) {
        let deadline=Instant::now()+Duration::from_secs(2);
        while !p() { assert!(Instant::now()<deadline,"trial deadline"); thread::sleep(Duration::from_millis(5)); }
    }
    #[test]
    fn teardown_trial_event_full_cancel_retains_value() {
        let (tx,rx)=mpsc::sync_channel(1);
        tx.send(1).unwrap();
        let stop=Cancel::default();let child=stop.clone();
        let (done,wait)=mpsc::channel();
        let t=thread::spawn(move || { done.send(child.send(&tx,2)).unwrap(); });
        assert!(wait.recv_timeout(Duration::from_millis(25)).is_err());
        stop.stop();
        assert_eq!(wait.recv_timeout(Duration::from_secs(1)).unwrap(),Err(2));
        t.join().unwrap();assert_eq!(rx.recv().unwrap(),1);
    }
    #[test]
    fn teardown_trial_active_event_order_is_lossless() {
        let (tx,rx)=mpsc::sync_channel(1);let stop=Cancel::default();
        let t=thread::spawn(move || { for v in 0..3 { stop.send(&tx,v).unwrap(); } });
        for v in 0..3 { assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(),v); }
        t.join().unwrap();
    }
    #[test]
    fn teardown_trial_queued_write_after_cancel_never_admitted() {
        let (tx,rx)=mpsc::sync_channel(1);tx.send(1).unwrap();
        let stop=Cancel::default();stop.stop();
        assert_eq!(rx.recv().unwrap(),1);assert!(stop.admit().is_none());
    }
    #[test]
    fn teardown_trial_admitted_write_retained_until_completion() {
        let group=TaskGroup::new(2);let (started,ready)=mpsc::channel();
        let (finish,wait)=mpsc::channel();
        let token=group.spawn("trial-post", move |stop| {
            let permit=stop.admit().unwrap();started.send(()).unwrap();
            wait.recv().unwrap();drop(permit);assert!(stop.admit().is_none());
        }).unwrap();
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        token.stop();group.reap_finished();assert!(!group.drained());
        finish.send(()).unwrap();
        until(|| {group.reap_finished();group.drained()});
    }
    #[test]
    fn teardown_trial_retired_reader_keeps_ownership_and_capacity() {
        let group=TaskGroup::new(2);
        let (a,ra)=mpsc::channel();let (b,rb)=mpsc::channel();
        let old=group.spawn("old",move |_|{ra.recv().unwrap();}).unwrap();
        old.stop();
        group.spawn("new",move |_|{rb.recv().unwrap();}).unwrap();
        assert!(group.spawn("overflow", |_|{}).is_err());group.reap_finished();
        assert!(!group.drained());a.send(()).unwrap();
        until(|| { group.reap_finished(); group.state.lock().unwrap().tasks.len()==1 });
        assert!(!group.drained());b.send(()).unwrap();
        until(|| {group.reap_finished();group.drained()});
    }
    #[test]
    fn teardown_trial_result_before_thread_exit_is_not_join_evidence() {
        let group=TaskGroup::new(1);
        let (tx,rx)=mpsc::channel();let (exit,wait)=mpsc::channel();
        let token=group.spawn("metadata-synthetic",move |_| {
            tx.send("result").unwrap();wait.recv().unwrap();
        }).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(),"result");
        group.reap_finished();assert!(!token.joined());assert!(!group.drained());
        exit.send(()).unwrap();
        until(|| {group.reap_finished();group.drained()});
        assert!(token.joined());
    }
    #[test]
    fn teardown_trial_panic_never_awards_drain_proof() {
        let group=TaskGroup::new(1);group.spawn("panic",|_|panic!("trial")).unwrap();
        until(|| {group.reap_finished();group.state.lock().unwrap().poisoned});
        assert!(!group.drained());assert!(group.spawn("new",|_|{}).is_err());
    }
    #[test]
    fn teardown_trial_early_session_guard_stops_all() {
        let group=TaskGroup::new(1);let (ack,rx)=mpsc::channel();
        let guard=SessionStop(group.clone());
        group.spawn("wait",move |stop| {until(||stop.stopped());ack.send(()).unwrap();}).unwrap();
        drop(guard);rx.recv_timeout(Duration::from_secs(1)).unwrap();
        until(|| {group.reap_finished();group.drained()});
    }
}

#[cfg(test)]
mod optional_capacity_tests{
    use super::*;
    #[test]
    fn extra_optional_slot_can_displace_foreground_under_existing_cap(){
        let group=TaskGroup::new(8);let mut releases=Vec::new();
        for _ in 0..3{
            let (tx,rx)=std::sync::mpsc::channel::<()>();
            group.spawn("normal",move |_|{let _=rx.recv();}).unwrap();releases.push(tx);
        }
        let (optional_release,optional_wait)=std::sync::mpsc::channel::<()>();
        let optional=group.spawn_optional("upnext",4,move |_|{let _=optional_wait.recv();}).unwrap();
        for _ in 0..2{
            let (tx,rx)=std::sync::mpsc::channel::<()>();
            group.spawn("normal",move |_|{let _=rx.recv();}).unwrap();releases.push(tx);
        }
        // Without this extra optional slot occupancy would be five and the
        // ordinary foreground headroom-two admission would succeed.
        assert!(group.spawn_optional("foreground",2, |_|{}).is_err());
        optional.stop();
        // Stop is not join; real transport may still be blocked.
        assert!(group.spawn_optional("foreground-after-stop",2, |_|{}).is_err());
        optional_release.send(()).unwrap();
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(2);
        while !optional.joined(){group.reap_finished();assert!(std::time::Instant::now()<deadline);std::thread::yield_now();}
        group.spawn_optional("foreground-after-join",2, |_|{}).unwrap();
        for tx in releases{tx.send(()).unwrap();}
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(2);
        while !group.drained(){group.reap_finished();assert!(std::time::Instant::now()<deadline);std::thread::yield_now();}
    }
    #[test]
    fn extra_display_does_not_consume_foreground_or_other_group_capacity(){
        let group=TaskGroup::new(8);let other=TaskGroup::new(8);
        let (finish,wait)=std::sync::mpsc::channel::<()>();
        let extra=group.spawn_extra_display(move |_|{let _=wait.recv();}).unwrap();
        assert!(group.regular_drained()&&!group.drained());
        assert!(other.spawn_extra_display(|_|panic!("global cap")).is_err());
        let mut releases=Vec::new();
        for _ in 0..5{
            let (tx,rx)=std::sync::mpsc::channel::<()>();
            group.spawn("normal",move |_|{let _=rx.recv();}).unwrap();releases.push(tx);
        }
        let (tx,rx)=std::sync::mpsc::channel::<()>();
        group.spawn_optional("foreground",2,move |_|{let _=rx.recv();}).unwrap();releases.push(tx);
        for _ in 0..2{
            let (tx,rx)=std::sync::mpsc::channel::<()>();
            group.spawn("normal",move |_|{let _=rx.recv();}).unwrap();releases.push(tx);
        }
        assert!(group.spawn("over-cap",|_|{}).is_err());
        group.stop_all();assert!(extra.stopped());
        assert!(other.spawn_extra_display(|_|{}).is_err()); // stop is not join
        finish.send(()).unwrap();
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(2);
        while !extra.joined(){group.reap_finished();assert!(std::time::Instant::now()<deadline);std::thread::yield_now();}
        for tx in releases{tx.send(()).unwrap();}
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(2);
        while !group.drained(){group.reap_finished();assert!(std::time::Instant::now()<deadline);std::thread::yield_now();}
    }
    #[test]
    fn optional_title_preserves_two_normal_slots(){
        let group=TaskGroup::new(4);
        let (a,ra)=std::sync::mpsc::channel::<()>();
        let (b,rb)=std::sync::mpsc::channel::<()>();
        let (c,rc)=std::sync::mpsc::channel::<()>();
        let (d,rd)=std::sync::mpsc::channel::<()>();
        group.spawn("normal-a",move |_|{ra.recv().unwrap();}).unwrap();
        group.spawn_optional("title",2,move |_|{rb.recv().unwrap();}).unwrap();
        assert!(group.spawn_optional("title-over-limit",2, |_|panic!("must not be admitted")).is_err());
        group.spawn("normal-c",move |_|{rc.recv().unwrap();}).unwrap();
        group.spawn("normal-d",move |_|{rd.recv().unwrap();}).unwrap();
        assert!(group.spawn("normal-over-limit", |_|panic!("must not be admitted")).is_err());
        for tx in [a,b,c,d]{tx.send(()).unwrap();}
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(2);
        while !group.drained(){group.reap_finished();assert!(std::time::Instant::now()<deadline);std::thread::yield_now();}
    }
}
