// Display-only foreground metadata. No speculative next/previous lookup.
// A small cache contains only successful metadata acquired for confirmed
// current video IDs. Cache hits never renew the original 300s freshness.
use serde_json::{json,Value};
use std::{sync::{Arc,mpsc,atomic::{AtomicBool,Ordering}},time::{Duration,Instant},thread};

const RETRY:Duration=Duration::from_secs(30);
const DISPLAY_TTL:Duration=Duration::from_secs(300);
const MAX_RECORDS:usize=3;
struct Cached {id:String,meta:Value,at:Instant}
impl Cached{fn fresh(&self)->bool{self.at.elapsed()<DISPLAY_TTL}}
pub(super) struct Reply(pub Value,pub u64);
struct Request{generation:u64,id:String,rx:mpsc::Receiver<Reply>}
struct Job(Arc<AtomicBool>);
impl Drop for Job{fn drop(&mut self){self.0.store(false,Ordering::Release);}}

pub(super) struct Lane{
    generation:u64,id:String,since:Instant,retry:Instant,complete:bool,
    request:Option<Request>,in_flight:Option<Arc<AtomicBool>>,
    confirmed:bool,pending_cache_at:Option<Instant>,cache:Vec<Cached>,
    #[cfg(any(test,feature="handoff-runtime"))] task:Option<super::teardown_trial::Cancel>,
}
fn valid_id(id:&str)->bool{id.len()==11&&id.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn bounded(v:&Value,max:usize)->Option<&str>{v.as_str().filter(|s|!s.trim().is_empty()&&s.len()<=max&&!s.chars().any(char::is_control))}
// Bound the display payload in its worker so remote JSON is never moved
// into or dropped under the realtime player's shared state lock.
fn display_meta(raw:&Value)->Value{
    json!({"title":bounded(&raw["title"],2048).unwrap_or(""),
        "author_name":bounded(&raw["author_name"],512).unwrap_or("")})
}
fn millis(t:Instant)->u64{t.elapsed().as_millis().min(u64::MAX as u128) as u64}
impl Lane{
    pub(super) fn new()->Self{
        let now=Instant::now();
        Self{generation:0,id:String::new(),since:now,retry:now,complete:false,request:None,in_flight:None,
            confirmed:false,pending_cache_at:None,cache:Vec::new(),
            #[cfg(any(test,feature="handoff-runtime"))] task:None}
    }
    pub(super) fn busy(&self)->bool{self.current_busy()}
    fn current_busy(&self)->bool{
        self.request.is_some()||self.in_flight.as_ref().is_some_and(|a|a.load(Ordering::Acquire))||self.task_pending()
    }
    fn task_pending(&self)->bool{
        #[cfg(any(test,feature="handoff-runtime"))] {return self.task.as_ref().is_some_and(|t|!t.joined());}
        #[cfg(not(any(test,feature="handoff-runtime")))] {false}
    }
    fn remember(&mut self,id:&str,meta:Value,at:Instant){
        if !valid_id(id)||at.elapsed()>=DISPLAY_TTL||bounded(&meta["title"],2048).is_none(){return;}
        self.cache.retain(|e|e.fresh()&&e.id!=id);
        if self.cache.len()>=MAX_RECORDS{self.cache.remove(0);}
        self.cache.push(Cached{id:id.into(),meta,at});
    }
    fn cache_hit(&self,id:&str)->Option<Value>{
        self.cache.iter().find(|e|e.id==id&&e.fresh()).map(|e|e.meta.clone())
    }
    // This entry point is called only from a same-frame positive main
    // receiver proof. A partial frame may show foreground metadata as before,
    // but cannot seed a revisit cache until the same generation is confirmed.
    // Only an explicit receiver main-video frame, never a public-state tick,
    // may initialize a lane after disconnect or session replacement.
    pub(super) fn observe_current(&mut self,id:&str,s:&mut Value){
        if valid_id(id)&&s["connection"]=="connected"&&s["video_id"]==id&&self.id!=id{self.invalidate(id,s);}
    }
    pub(super) fn confirm_current(&mut self,id:&str,s:&mut Value){
        if !valid_id(id)||s["connection"]!="connected"||s["video_id"]!=id{return;}
        // Reconnect can retain the same public video ID even though its lane
        // was reset. Re-establish this exact generation from positive proof.
        if self.id!=id{self.invalidate(id,s);}
        self.confirmed=true;
        if let Some(at)=self.pending_cache_at.take(){
            let meta=json!({"title":bounded(&s["title"],2048).unwrap_or(""),"author_name":bounded(&s["author"],512).unwrap_or("")});
            self.remember(id,meta,at);
        }
    }
    fn apply_ready(&mut self,s:&mut Value,meta:&Value){
        if let Some(title)=bounded(&meta["title"],2048){
            s["title"]=json!(title);
            s["author"]=json!(bounded(&meta["author_name"],512).unwrap_or(""));
            s["title_fetch_status"]=json!("ready");s["title_ready_ms"]=json!(millis(self.since));
            self.complete=true;
        }
    }
    pub(super) fn invalidate(&mut self,id:&str,s:&mut Value){
        let connected=valid_id(id)&&s["connection"]=="connected"&&s["video_id"]==id;
        if connected{self.cache.retain(Cached::fresh);}
        else{self.cache.clear();}
        let now=Instant::now();self.generation=self.generation.wrapping_add(1);self.id=id.into();
        self.since=now;self.retry=now;self.complete=false;self.confirmed=false;self.pending_cache_at=None;
        // Stale replies cannot paint new video or populate its cache; retain
        // terminal task token until the real worker exits for handoff safety.
        self.request=None;
        s["title"]=json!("");s["author"]=json!("");
        #[cfg(any(test,feature="handoff-runtime"))]
        if let Some(task)=self.task.as_ref(){task.stop();}
        s["title_fetch_status"]=if valid_id(id){json!("queued")}else{Value::Null};
        for k in ["title_fetch_ms","title_queue_ms","title_ready_ms"]{s[k]=Value::Null;}
        if connected{if let Some(meta)=self.cache_hit(id){self.apply_ready(s,&meta);}}
    }
    fn can_start(&self)->bool{
        valid_id(&self.id)&&!self.complete&&Instant::now()>=self.retry&&!self.current_busy()
    }
    fn poll(&mut self,s:&mut Value){
        #[cfg(any(test,feature="handoff-runtime"))]
        if self.task.as_ref().is_some_and(|t|t.joined()){self.task=None;}
        if self.in_flight.as_ref().is_some_and(|t|!t.load(Ordering::Acquire)){self.in_flight=None;}
        let Some(req)=self.request.as_ref()else{return;};
        let result=match req.rx.try_recv(){
            Ok(v)=>Some(v),
            Err(mpsc::TryRecvError::Disconnected)=>None,
            Err(mpsc::TryRecvError::Empty)=>return,
        };
        let req=self.request.take().unwrap();
        if req.generation!=self.generation||req.id!=self.id||s["video_id"]!=req.id||s["connection"]!="connected"{return;}
        if let Some(Reply(meta,ms))=result{
            s["title_fetch_ms"]=json!(ms);
            if bounded(&meta["title"],2048).is_some(){
                self.apply_ready(s,&meta);
                let at=Instant::now();
                if self.confirmed{self.remember(&req.id,display_meta(&meta),at);}
                else{self.pending_cache_at=Some(at);}
                return;
            }
        }
        // No title was obtained. Retry only this same video, never hide
        // an already accepted title or alter segment retry state.
        s["title_fetch_status"]=json!("failed");self.retry=Instant::now()+RETRY;
    }
    #[cfg(any(test,feature="handoff-runtime"))]
    fn defer_capacity(&mut self,s:&mut Value){
        // Nothing reached the network; retry optional admission soon, not
        // on the 30s endpoint-failure timer. This reuses the existing tick.
        self.request=None;self.retry=Instant::now()+Duration::from_secs(1);
        s["title_fetch_status"]=json!("queued");s["title_queue_ms"]=Value::Null;
    }
    pub(super) fn tick(&mut self,id:&str,s:&mut Value,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        if s["connection"]!="connected"||s["video_id"]!=id||!valid_id(id)||self.id!=id{return;}
        self.poll(s);
        if !self.can_start(){return;}
        // Host fixtures explicitly inject deterministic replies; never
        // trigger external requests while running unit tests.
        if cfg!(test){return;}
        let(tx,rx)=mpsc::channel();let id=self.id.clone();let generation=self.generation;
        self.request=Some(Request{generation,id:id.clone(),rx});
        s["title_fetch_status"]=json!("pending");s["title_queue_ms"]=json!(millis(self.since));s["title_fetch_ms"]=Value::Null;
        let active=Arc::new(AtomicBool::new(true));self.in_flight=Some(active.clone());
        let job=Job(active);
        let fetch=move |#[cfg(any(test,feature="handoff-runtime"))] stop:Option<super::teardown_trial::Cancel>|{
            let _job=job;
            #[cfg(any(test,feature="handoff-runtime"))]
            if stop.as_ref().is_some_and(|t|t.stopped()){return;}
            let at=Instant::now();
            // Existing foreground title path, endpoint and retry semantics.
            let raw=super::net::json(&format!("https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}&format=json"),None).unwrap_or_default();
            let meta=display_meta(&raw);drop(raw);
            #[cfg(any(test,feature="handoff-runtime"))]
            if stop.as_ref().is_some_and(|t|t.stopped()){return;}
            let _=tx.send(Reply(meta,millis(at)));
        };
        #[cfg(not(any(test,feature="handoff-runtime")))]
        let _=thread::Builder::new().name("title-metadata".into()).spawn(fetch);
        #[cfg(any(test,feature="handoff-runtime"))]
        if let Some(group)=group{
            let child=group.clone();
            match group.spawn_optional("title-metadata",2,move |stop|{
                let _scope=super::net::trial_scope(child,Some(stop.clone()));fetch(Some(stop));
            }){
                Ok(task)=>self.task=Some(task),
                Err(e) if e.kind()==std::io::ErrorKind::WouldBlock=>self.defer_capacity(s),
                Err(_)=>{} // terminal sender drop becomes ordinary retry
            }
        }else{
            let _=thread::Builder::new().name("title-metadata".into()).spawn(move ||fetch(None));
        }
    }
    #[cfg(test)]
    pub(super) fn test_pending(&mut self)->mpsc::Sender<Reply>{
        let(tx,rx)=mpsc::channel();self.request=Some(Request{generation:self.generation,id:self.id.clone(),rx});tx
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    fn state(id:&str)->Value{json!({"connection":"connected","video_id":id,"title":"","author":""})}
    #[test]fn only_bounded_valid_display_fields_leave_the_worker(){
        let raw=json!({"title":"Tên video","author_name":"Kênh","extra":"x".repeat(2*1024*1024)});
        assert_eq!(display_meta(&raw),json!({"title":"Tên video","author_name":"Kênh"}));
        assert_eq!(display_meta(&json!({"title":"x".repeat(2049),"author_name":"y".repeat(513)})),
            json!({"title":"","author_name":""}));
        assert_eq!(display_meta(&json!({"title":"🙂".repeat(512),"author_name":"A\nB"})),
            json!({"title":"🙂".repeat(512),"author_name":""}));
    }
    #[test]fn current_identity_accepts_one_bounded_title_and_policy_independent_ready(){
        let mut s=state("abcdefghijk");let mut lane=Lane::new();lane.invalidate("abcdefghijk",&mut s);
        assert!(lane.can_start());let tx=lane.test_pending();assert!(!lane.can_start());
        tx.send(Reply(json!({"title":"Fixture","author_name":"Channel"}),32)).map_err(|_|()).unwrap();
        lane.poll(&mut s);assert_eq!(s["title"],"Fixture");assert_eq!(s["title_fetch_ms"],32);assert!(!lane.can_start());
        s["_segment_policy_epoch"]=json!(42);lane.tick("abcdefghijk",&mut s,None);assert_eq!(s["title"],"Fixture");assert!(!lane.can_start());
    }
    #[test]fn retry_is_local_to_title_video_and_old_worker_remains_bounded(){
        let mut s=state("abcdefghijk");let mut lane=Lane::new();lane.invalidate("abcdefghijk",&mut s);
        let tx=lane.test_pending();tx.send(Reply(json!({}),12)).map_err(|_|()).unwrap();lane.poll(&mut s);assert_eq!(s["title_fetch_status"],"failed");assert!(!lane.can_start());
        let active=Arc::new(AtomicBool::new(true));let job=Job(active.clone());lane.in_flight=Some(active);
        let old=lane.test_pending();s=state("01234567890");lane.invalidate("01234567890",&mut s);
        assert!(old.send(Reply(json!({"title":"stale"}),8)).is_err());assert!(!lane.can_start());
        drop(job);lane.poll(&mut s);assert!(lane.can_start(),"new video does not inherit retry");
        let fresh=lane.test_pending();fresh.send(Reply(json!({"title":"New"}),8)).map_err(|_|()).unwrap();
        lane.poll(&mut s);assert_eq!(s["title"],"New");
    }
    #[test]fn stale_generation_cannot_set_title_or_retry(){
        let mut s=state("abcdefghijk");let mut lane=Lane::new();lane.invalidate("abcdefghijk",&mut s);
        let old=lane.generation;s=state("01234567890");lane.invalidate("01234567890",&mut s);
        let(tx,rx)=mpsc::channel();lane.request=Some(Request{generation:old,id:"abcdefghijk".into(),rx});
        tx.send(Reply(json!({"title":"old"}),7)).map_err(|_|()).unwrap();
        lane.poll(&mut s);assert_eq!(s["title"],"");assert_eq!(s["title_fetch_status"],"queued");assert!(lane.can_start());
    }
    #[test]fn optional_capacity_deferral_is_short_and_not_a_network_failure(){
        let mut s=state("abcdefghijk");let mut lane=Lane::new();lane.invalidate("abcdefghijk",&mut s);
        let tx=lane.test_pending();lane.defer_capacity(&mut s);
        assert!(tx.send(Reply(json!({"title":"unexpected"}),0)).is_err());
        assert_eq!(s["title_fetch_status"],"queued");assert!(s["title_queue_ms"].is_null());
        assert!(!lane.can_start()&&lane.retry<Instant::now()+Duration::from_secs(2));
        lane.retry=Instant::now();assert!(lane.can_start());
    }
    fn foreground(lane:&mut Lane,s:&mut Value,id:&str,title:&str,confirmed:bool){
        lane.invalidate(id,s);
        if confirmed{lane.confirm_current(id,s);}
        assert!(lane.can_start());let tx=lane.test_pending();
        tx.send(Reply(json!({"title":title,"author_name":"Fixture Author"}),7)).map_err(|_|()).unwrap();
        lane.poll(s);assert_eq!(s["title"],title);assert!(lane.complete);
    }
    #[test]fn confirmed_foreground_revisit_is_immediate_exact_and_does_not_renew_ttl(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");
        foreground(&mut lane,&mut s,"abcdefghijk","First",true);
        let at=lane.cache[0].at;
        lane.tick("abcdefghijk",&mut s,None);assert!(!lane.can_start());
        s=state("01234567890");foreground(&mut lane,&mut s,"01234567890","Second",true);
        s=state("abcdefghijk");lane.invalidate("abcdefghijk",&mut s);
        assert_eq!(s["title"],"First");assert_eq!(s["author"],"Fixture Author");
        assert!(s["title_fetch_ms"].is_null()&&s["title_queue_ms"].is_null());
        lane.confirm_current("abcdefghijk",&mut s);
        assert!(!lane.can_start()&&lane.cache.iter().find(|c|c.id=="abcdefghijk").unwrap().at==at);
        s=state("ABCDEFGHIJK");lane.invalidate("ABCDEFGHIJK",&mut s);
        assert_eq!(s["title"],"");assert!(lane.can_start());
    }
    #[test]fn partial_foreground_requires_same_generation_positive_confirmation_to_cache(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");
        foreground(&mut lane,&mut s,"abcdefghijk","Partial",false);
        assert!(lane.cache.is_empty());
        lane.confirm_current("01234567890",&mut s);assert!(lane.cache.is_empty());
        let at=lane.pending_cache_at.unwrap();lane.confirm_current("abcdefghijk",&mut s);
        assert_eq!(lane.cache.len(),1);assert_eq!(lane.cache[0].at,at);
        s=state("01234567890");foreground(&mut lane,&mut s,"01234567890","Unconfirmed",false);
        s=state("ABCDEFGHIJK");lane.invalidate("ABCDEFGHIJK",&mut s);
        lane.confirm_current("ABCDEFGHIJK",&mut s);
        assert!(lane.cache_hit("01234567890").is_none());assert!(lane.pending_cache_at.is_none());
    }
    #[test]fn cache_limit_expiry_failure_disconnect_and_generation_are_bounded(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");
        for (id,title) in [("abcdefghijk","A"),("01234567890","B"),("ABCDEFGHIJK","C"),("ZYXWVUTSRQP","D")]{
            s=state(id);foreground(&mut lane,&mut s,id,title,true);
            assert!(lane.cache.len()<=MAX_RECORDS);
        }
        assert!(lane.cache_hit("abcdefghijk").is_none());
        lane.cache[0].at=Instant::now()-Duration::from_secs(301);
        let expired=lane.cache[0].id.clone();s=state(&expired);lane.invalidate(&expired,&mut s);
        assert!(lane.can_start());let tx=lane.test_pending();tx.send(Reply(json!({}),1)).map_err(|_|()).unwrap();lane.poll(&mut s);
        assert!(lane.cache_hit(&expired).is_none());
        let old=lane.test_pending();s["connection"]=json!("disconnected");lane.invalidate("",&mut s);
        assert!(old.send(Reply(json!({"title":"stale"}),1)).is_err());assert!(lane.cache.is_empty());
        assert_eq!(s["title"],"");assert!(s["title_fetch_status"].is_null());
        s=state("ZYXWVUTSRQP");lane.confirm_current("ZYXWVUTSRQP",&mut s);assert!(lane.can_start()&&lane.confirmed);
        let tx=lane.test_pending();tx.send(Reply(json!({"title":"Reconnect"}),4)).map_err(|_|()).unwrap();lane.poll(&mut s);
        assert_eq!(lane.cache_hit("ZYXWVUTSRQP").unwrap()["title"],"Reconnect");
    }
    #[test]fn heartbeat_does_not_reinitialize_stale_public_video(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");
        foreground(&mut lane,&mut s,"abcdefghijk","Before disconnect",true);
        lane.invalidate("",&mut s);s["connection"]=json!("disconnected");
        s["connection"]=json!("connected");lane.tick("abcdefghijk",&mut s,None);
        assert!(s["title_fetch_status"].is_null()&&s["title"]==""&&!lane.can_start());
        lane.observe_current("abcdefghijk",&mut s);
        assert!(lane.can_start()&&!lane.confirmed&&s["title_fetch_status"]=="queued");
        lane.confirm_current("abcdefghijk",&mut s);assert!(lane.confirmed);
    }
    #[test]fn task_retirement_is_required_even_after_receiver_drop(){
        let mut s=state("abcdefghijk");let mut lane=Lane::new();lane.invalidate("abcdefghijk",&mut s);
        let group=super::super::teardown_trial::TaskGroup::new(1);let (finish,wait)=mpsc::channel();
        let token=group.spawn("title-test",move |cancel|{wait.recv().unwrap();assert!(cancel.stopped());}).unwrap();
        lane.task=Some(token.clone());lane.invalidate("",&mut s);assert!(lane.busy());
        s=state("01234567890");lane.invalidate("01234567890",&mut s);assert!(!lane.can_start());
        finish.send(()).unwrap();let until=Instant::now()+Duration::from_secs(2);
        while !token.joined(){group.reap_finished();assert!(Instant::now()<until);thread::sleep(Duration::from_millis(2));}
        lane.poll(&mut s);assert!(lane.can_start());
    }
}
