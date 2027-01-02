// Display-only foreground metadata and one opportunistic receiver UpNext.
// No queue prediction, periodic fetch or retry. Provisional UpNext metadata
// is promoted only for its exact confirmed current ID. Cache hits never
// renew the original 300s freshness.
use serde_json::{json,Value};
use std::{sync::{Arc,mpsc,atomic::{AtomicBool,Ordering}},time::{Duration,Instant},thread};

const RETRY:Duration=Duration::from_secs(30);
const DISPLAY_TTL:Duration=Duration::from_secs(300);
const MAX_RECORDS:usize=3;
struct Cached {id:String,meta:Value,at:Instant,provisional:bool,ad_origin:bool}
impl Cached{fn fresh(&self)->bool{self.at.elapsed()<DISPLAY_TTL}}
pub(super) struct Reply(pub Value,pub u64);
struct Request{generation:u64,id:String,rx:mpsc::Receiver<Reply>}
struct Job(Arc<AtomicBool>);
impl Drop for Job{fn drop(&mut self){self.0.store(false,Ordering::Release);}}

pub(super) struct Lane{
    generation:u64,id:String,since:Instant,retry:Instant,complete:bool,
    request:Option<Request>,in_flight:Option<Arc<AtomicBool>>,
    confirmed:bool,pending_cache_at:Option<Instant>,cache:Vec<Cached>,
    upnext_attempted:bool,ad_attempted:bool,next_target:Option<String>,next_at:Option<Instant>,next_ad_epoch:Option<Instant>,next_request:Option<Request>,
    #[cfg(any(test,feature="handoff-runtime"))] next_task:Option<super::teardown_trial::Cancel>,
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
#[cfg(any(test,feature="handoff-runtime"))]
fn append_next_body(body:&mut Vec<u8>,chunk:&[u8])->super::Result<()>{
    if chunk.len()>16384usize.saturating_sub(body.len()){return Err("optional display oversized".into());}
    body.extend_from_slice(chunk);Ok(())
}
fn millis(t:Instant)->u64{t.elapsed().as_millis().min(u64::MAX as u128) as u64}
impl Lane{
    pub(super) fn new()->Self{
        let now=Instant::now();
        Self{generation:0,id:String::new(),since:now,retry:now,complete:false,request:None,in_flight:None,
            confirmed:false,pending_cache_at:None,cache:Vec::new(),
            upnext_attempted:false,ad_attempted:false,next_target:None,next_at:None,next_ad_epoch:None,next_request:None,
            #[cfg(any(test,feature="handoff-runtime"))] next_task:None,
            #[cfg(any(test,feature="handoff-runtime"))] task:None}
    }
    pub(super) fn busy(&self)->bool{self.current_busy()||self.next_busy()}
    fn current_busy(&self)->bool{
        self.request.is_some()||self.in_flight.as_ref().is_some_and(|a|a.load(Ordering::Acquire))||self.task_pending()
    }
    fn task_pending(&self)->bool{
        #[cfg(any(test,feature="handoff-runtime"))] {return self.task.as_ref().is_some_and(|t|!t.joined());}
        #[cfg(not(any(test,feature="handoff-runtime")))] {false}
    }
    fn next_busy(&self)->bool{
        if self.next_request.is_some(){return true;}
        #[cfg(any(test,feature="handoff-runtime"))] {return self.next_task.as_ref().is_some_and(|t|!t.joined());}
        #[cfg(not(any(test,feature="handoff-runtime")))] {false}
    }
    // Drop in-flight results immediately; retain the task token until join.
    // Only a completed exact candidate may survive a known video transition.
    pub(super) fn cancel_next(&mut self,keep:Option<&str>){
        self.next_request=None;self.next_target=None;self.next_at=None;self.next_ad_epoch=None;
        #[cfg(any(test,feature="handoff-runtime"))]
        if let Some(t)=self.next_task.as_ref(){t.stop();}
        self.cache.retain(|e|!e.provisional||keep==Some(e.id.as_str()));
    }
    fn remember(&mut self,id:&str,meta:Value,at:Instant){
        if !valid_id(id)||at.elapsed()>=DISPLAY_TTL||bounded(&meta["title"],2048).is_none(){return;}
        self.cache.retain(|e|e.fresh()&&e.id!=id);
        if self.cache.len()>=MAX_RECORDS{self.cache.remove(0);}
        self.cache.push(Cached{id:id.into(),meta,at,provisional:false,ad_origin:false});
    }
    fn cache_hit(&self,id:&str)->Option<Value>{
        self.cache.iter().find(|e|e.id==id&&e.fresh()&&!e.provisional).map(|e|e.meta.clone())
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
        }else if !self.complete&&!self.current_busy(){
            if let Some(i)=self.cache.iter().position(|e|e.provisional&&e.id==id&&e.fresh()){
                self.cache[i].provisional=false;self.cache[i].ad_origin=false;
                let meta=self.cache[i].meta.clone();self.apply_ready(s,&meta);
            }
        }
        // A current foreground request is never postponed for optional data.
        self.cache.retain(|e|!e.provisional||e.id!=id);
    }
    // An independently accepted explicit current buffering frame can
    // identify an exact ad-content candidate for display only. It is not
    // Playing confirmation, and never enables UpNext or any policy gate.
    pub(super) fn confirm_ad_buffering(&mut self,id:&str,s:&mut Value){
        if !valid_id(id)||s["connection"]!="connected"||s["video_id"]!=id||
            s["ad_active"]!=false||s["playback"]!=3||self.id!=id||self.complete||self.current_busy(){return;}
        if let Some(i)=self.cache.iter().position(|e|e.provisional&&e.ad_origin&&e.id==id&&e.fresh()){
            self.cache[i].provisional=false;self.cache[i].ad_origin=false;
            let meta=self.cache[i].meta.clone();self.apply_ready(s,&meta);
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
        self.cancel_next(if connected{Some(id)}else{None});
        self.upnext_attempted=false;self.ad_attempted=false;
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
    // One real receiver event, no pending target/retry/predictive queue.
    pub(super) fn observe_upnext(&mut self,id:&str,s:&Value,allowed:bool,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        if s["ad_active"]==true{return;}
        if self.next_target.as_deref().is_some_and(|old|old!=id)||!valid_id(id)
            ||self.cache.iter().any(|e|e.provisional&&e.id!=id){
            self.cancel_next(None);
        }
        if !allowed||!self.confirmed||!self.complete||self.current_busy()||self.next_busy()
            ||self.upnext_attempted||!valid_id(id)||self.id==id||s["video_id"]!=self.id
            ||s["connection"]!="connected"||s["ad_active"]!=false{return;}
        self.cache.retain(Cached::fresh);
        if self.cache.iter().any(|e|e.id==id)||self.cache.len()>=MAX_RECORDS{return;}
        self.start_extra(id,None,
            #[cfg(any(test,feature="handoff-runtime"))] group);
    }
    // Shared optional slot: new ad epochs retire old evidence and may
    // make one fresh event-driven attempt, never a periodic retry.
    pub(super) fn begin_ad_content(&mut self){
        self.cancel_next(None);self.ad_attempted=false;
    }
    pub(super) fn cancel_ad_content(&mut self){
        if self.next_ad_epoch.is_some(){self.cancel_next(None);}
        self.cache.retain(|e|!e.ad_origin||!e.provisional);
    }
    pub(super) fn finish_ad_content(&mut self,epoch:Instant,hint:Option<&str>){
        if self.next_ad_epoch==Some(epoch){self.cancel_next(hint);}
        else{self.cancel_ad_content();}
    }
    pub(super) fn reconcile_ad_current(&mut self,id:&str){
        self.cache.retain(|e|!e.ad_origin||!e.provisional||e.id==id);
    }
    pub(super) fn observe_ad_content(&mut self,id:&str,s:&Value,epoch:Instant,allowed:bool,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        if !allowed||!valid_id(id)||self.id==id||self.current_busy()||self.next_busy()||
            self.ad_attempted||s["connection"]!="connected"||s["ad_active"]!=true||
            // Never compete with an eligible foreground lookup. A preroll
            // from Home may have no known current ID yet.
            (valid_id(&self.id)&&(!self.confirmed||!self.complete))||
            s["video_id"].as_str().unwrap_or("")!=self.id{return;}
        self.cache.retain(Cached::fresh);
        if self.cache.iter().any(|e|e.id==id)||self.cache.len()>=MAX_RECORDS{return;}
        self.start_extra(id,Some(epoch),
            #[cfg(any(test,feature="handoff-runtime"))] group);
    }
    fn start_extra(&mut self,id:&str,ad_epoch:Option<Instant>,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        if ad_epoch.is_some(){self.ad_attempted=true;}else{self.upnext_attempted=true;}
        // The ordinary foreground task group remains unchanged. No untracked
        // or detached optional worker on non-handoff builds.
        #[cfg(any(test,feature="handoff-runtime"))]
        {
            self.next_target=Some(id.into());self.next_at=Some(Instant::now());self.next_ad_epoch=ad_epoch;
            if cfg!(test){return;}
            let Some(group)=group else{return;};
            let(tx,rx)=mpsc::channel();let target=id.to_owned();let generation=self.generation;
            let child=group.clone();
            let result=group.spawn_extra_display(move |stop|{
                let _scope=super::net::trial_scope(child,Some(stop.clone()));
                let mut body=Vec::new();
                let result=super::net::optional_display_request(&target,stop.clone(),|chunk|{
                    if stop.stopped(){return Err("optional display cancelled".into());}
                    append_next_body(&mut body,chunk)
                });
                if result.is_err()||stop.stopped(){return;}
                let raw=serde_json::from_slice::<Value>(&body).unwrap_or_default();
                let _=tx.send(Reply(display_meta(&raw),0));
            });
            if let Ok(task)=result{
                self.next_task=Some(task);self.next_request=Some(Request{generation,id:id.into(),rx});
            }
        }
    }
    fn poll_next(&mut self,s:&Value){self.poll_extra(s,None);}
    pub(super) fn poll_ad_content(&mut self,s:&Value,epoch:Instant,positive:bool){
        if self.next_ad_epoch!=Some(epoch){return;}
        if !positive{self.cancel_ad_content();return;}
        self.poll_extra(s,Some(epoch));
    }
    fn poll_extra(&mut self,s:&Value,ad_epoch:Option<Instant>){
        #[cfg(any(test,feature="handoff-runtime"))]
        if self.next_task.as_ref().is_some_and(|t|t.joined()){self.next_task=None;}
        let Some(req)=self.next_request.as_ref()else{return;};
        let result=match req.rx.try_recv(){
            Ok(v)=>Some(v),Err(mpsc::TryRecvError::Disconnected)=>None,Err(mpsc::TryRecvError::Empty)=>return,
        };
        let req=self.next_request.take().unwrap();
        if req.generation!=self.generation||self.next_target.as_deref()!=Some(req.id.as_str())||
            self.next_at.is_none_or(|at|at.elapsed()>=DISPLAY_TTL)||self.next_ad_epoch!=ad_epoch||
            s["connection"]!="connected"||s["video_id"].as_str().unwrap_or("")!=self.id||
            (ad_epoch.is_none()&&(!self.confirmed||!self.complete||s["ad_active"]!=false))||
            (ad_epoch.is_some()&&(s["ad_active"]!=true||self.current_busy())){return;}
        if let Some(Reply(meta,_))=result{
            self.cache.retain(Cached::fresh);
            if bounded(&meta["title"],2048).is_some()&&self.cache.len()<MAX_RECORDS&&!self.cache.iter().any(|e|e.id==req.id){
                self.cache.push(Cached{id:req.id,meta:display_meta(&meta),at:Instant::now(),provisional:true,ad_origin:ad_epoch.is_some()});
            }
        }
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
        self.poll_next(s);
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
    pub(super) fn test_next_pending(&mut self)->Option<mpsc::Sender<Reply>>{
        let id=self.next_target.clone()?;
        let(tx,rx)=mpsc::channel();self.next_request=Some(Request{generation:self.generation,id,rx});Some(tx)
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
    fn next_fixture()->(Lane,Value){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        foreground(&mut lane,&mut s,"abcdefghijk","Current",true);
        (lane,s)
    }
    #[test]fn ad_epoch_and_upnext_have_independent_once_budgets(){
        let(mut lane,mut s)=next_fixture();
        lane.observe_upnext("01234567890",&s,true,None);
        let old=lane.test_next_pending().unwrap();
        assert!(lane.upnext_attempted&&!lane.ad_attempted);
        lane.begin_ad_content();assert!(old.send(Reply(json!({"title":"Old"}),0)).is_err());
        s["ad_active"]=json!(true);let epoch=Instant::now();
        // Same-video midroll with no eligible ad content. Ending it
        // must not reopen the already-used per-video UpNext budget.
        lane.finish_ad_content(epoch,None);s["ad_active"]=json!(false);
        lane.confirm_current("abcdefghijk",&mut s);
        lane.observe_upnext("01234567890",&s,true,None);
        assert!(lane.upnext_attempted&&lane.next_target.is_none());
        let(mut lane,mut s)=next_fixture();
        lane.begin_ad_content();s["ad_active"]=json!(true);
        lane.observe_ad_content("ABCDEFGHIJK",&s,epoch,true,None);
        let old=lane.test_next_pending().unwrap();
        assert!(lane.ad_attempted&&!lane.upnext_attempted);
        lane.finish_ad_content(epoch,Some("ABCDEFGHIJK"));
        assert!(old.send(Reply(json!({"title":"Late"}),0)).is_err());
        s["ad_active"]=json!(false);lane.confirm_current("abcdefghijk",&mut s);
        lane.observe_upnext("01234567890",&s,true,None);
        assert!(lane.upnext_attempted&&lane.next_target.as_deref()==Some("01234567890"));
    }
    #[test]fn ad_content_shares_optional_slot_and_expiry_and_cache_budget(){
        let(mut lane,mut s)=next_fixture();
        lane.observe_upnext("01234567890",&s,true,None);
        let old=lane.test_next_pending().unwrap();
        lane.begin_ad_content();assert!(old.send(Reply(json!({"title":"Old"}),0)).is_err());
        s["ad_active"]=json!(true);let epoch=Instant::now();
        lane.observe_ad_content("ABCDEFGHIJK",&s,epoch,true,None);
        let tx=lane.test_next_pending().unwrap();
        lane.observe_upnext("01234567890",&s,false,None); // not allowed to replace ad origin
        assert_eq!(lane.next_target.as_deref(),Some("ABCDEFGHIJK"));
        tx.send(Reply(json!({"title":"Content"}),0)).map_err(|_|()).unwrap();
        lane.poll_ad_content(&s,epoch,true);
        assert!(lane.cache.iter().any(|c|c.ad_origin&&c.provisional));
        lane.finish_ad_content(epoch,Some("ABCDEFGHIJK"));
        lane.reconcile_ad_current("01234567890");assert!(!lane.cache.iter().any(|c|c.ad_origin));
        // Expired result cannot become a provisional cache entry.
        lane.begin_ad_content();lane.observe_ad_content("ABCDEFGHIJK",&s,epoch,true,None);
        let tx=lane.test_next_pending().unwrap();lane.next_at=Some(Instant::now()-Duration::from_secs(301));
        tx.send(Reply(json!({"title":"Expired"}),0)).map_err(|_|()).unwrap();lane.poll_ad_content(&s,epoch,true);
        assert!(!lane.cache.iter().any(|c|c.ad_origin));assert!(lane.cache.len()<=MAX_RECORDS);
    }
    #[test]fn upnext_only_after_ready_and_once_per_generation(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        lane.invalidate("abcdefghijk",&mut s);lane.confirm_current("abcdefghijk",&mut s);
        lane.observe_upnext("01234567890",&s,true,None);assert!(lane.next_target.is_none());
        let tx=lane.test_pending();tx.send(Reply(json!({"title":"Current"}),4)).map_err(|_|()).unwrap();lane.poll(&mut s);
        for id in ["","bad","abcdefghijk","0123456789!"]{lane.observe_upnext(id,&s,true,None);assert!(lane.next_target.is_none());}
        lane.observe_upnext("01234567890",&s,false,None);assert!(lane.next_target.is_none());
        lane.observe_upnext("01234567890",&s,true,None);let tx=lane.test_next_pending().unwrap();
        lane.observe_upnext("01234567890",&s,true,None);assert!(lane.next_busy());
        tx.send(Reply(json!({"title":"Next","author_name":"Author","unused":"untrusted"}),5)).map_err(|_|()).unwrap();
        lane.poll_next(&s);assert_eq!(s["title"],"Current");assert!(lane.cache_hit("01234567890").is_none());
        assert!(lane.cache.iter().any(|e|e.id=="01234567890"&&e.provisional&&e.meta.get("unused").is_none()));
        let at=lane.cache.iter().find(|e|e.id=="01234567890").unwrap().at;
        s["video_id"]=json!("01234567890");lane.invalidate("01234567890",&mut s);
        assert_eq!(s["title"],""); // partial next ID never paints provisional title
        lane.confirm_current("01234567890",&mut s);
        assert_eq!(s["title"],"Next");assert_eq!(lane.cache.iter().find(|e|e.id=="01234567890").unwrap().at,at);
        assert!(s["title_fetch_ms"].is_null()&&!lane.can_start());
    }
    #[test]fn upnext_changed_withdrawn_unrelated_or_reconnect_drops_candidate(){
        for changed in ["","ABCDEFGHIJK"]{
            let(mut lane,s)=next_fixture();
            lane.observe_upnext("01234567890",&s,true,None);let tx=lane.test_next_pending().unwrap();
            lane.observe_upnext(changed,&s,true,None);assert!(tx.send(Reply(json!({"title":"Stale"}),1)).is_err());
            assert!(lane.next_target.is_none()&&lane.upnext_attempted);
        }
        for disconnect in [false,true]{
            let(mut lane,mut s)=next_fixture();lane.observe_upnext("01234567890",&s,true,None);
            let tx=lane.test_next_pending().unwrap();
            if disconnect{s["connection"]=json!("disconnected");lane.invalidate("",&mut s);}
            else{s["video_id"]=json!("ABCDEFGHIJK");lane.invalidate("ABCDEFGHIJK",&mut s);}
            assert!(tx.send(Reply(json!({"title":"Stale"}),1)).is_err());
            assert!(!lane.cache.iter().any(|e|e.provisional));assert!(!lane.upnext_attempted);
            if !disconnect{assert!(lane.can_start(),"new foreground priority");}
        }
    }
    #[test]fn upnext_changed_after_pending_target_purges_completed_provisional(){
        let(mut lane,mut s)=next_fixture();lane.observe_upnext("01234567890",&s,true,None);
        let tx=lane.test_next_pending().unwrap();tx.send(Reply(json!({"title":"B"}),1)).map_err(|_|()).unwrap();
        lane.poll_next(&s);assert!(lane.cache.iter().any(|e|e.provisional));
        lane.cancel_next(Some("01234567890")); // pending B, completed exact allowed
        assert!(lane.next_target.is_none()&&lane.cache.iter().any(|e|e.provisional));
        lane.observe_upnext("ABCDEFGHIJK",&s,false,None); // explicit changed target even with no active target
        assert!(!lane.cache.iter().any(|e|e.provisional));
        s["video_id"]=json!("01234567890");lane.invalidate("01234567890",&mut s);
        lane.confirm_current("01234567890",&mut s);assert_eq!(s["title"],"");assert!(lane.can_start());
    }
    #[test]fn upnext_transport_body_is_bounded_and_old_hint_reply_is_rejected(){
        let mut body=Vec::new();append_next_body(&mut body,&[0;8192]).unwrap();append_next_body(&mut body,&[0;8192]).unwrap();
        assert!(append_next_body(&mut body,&[0]).is_err());assert_eq!(body.len(),16384);
        let(mut lane,s)=next_fixture();lane.observe_upnext("01234567890",&s,true,None);
        let tx=lane.test_next_pending().unwrap();lane.next_at=Some(Instant::now()-Duration::from_secs(301));
        tx.send(Reply(json!({"title":"Old hint"}),1)).map_err(|_|()).unwrap();lane.poll_next(&s);
        assert!(!lane.cache.iter().any(|e|e.provisional));
    }
    #[test]fn upnext_failure_expiry_cap_and_foreground_win(){
        let(mut lane,mut s)=next_fixture();
        lane.observe_upnext("01234567890",&s,true,None);let tx=lane.test_next_pending().unwrap();
        tx.send(Reply(json!({"author_name":"No title"}),1)).map_err(|_|()).unwrap();lane.poll_next(&s);
        assert!(!lane.cache.iter().any(|e|e.provisional));
        lane.observe_upnext("01234567890",&s,true,None);assert!(lane.next_request.is_none(),"no retry");
        let(mut lane,mut s)=next_fixture();lane.observe_upnext("01234567890",&s,true,None);let tx=lane.test_next_pending().unwrap();
        tx.send(Reply(json!({"title":"Expired"}),1)).map_err(|_|()).unwrap();lane.poll_next(&s);
        lane.cache.iter_mut().find(|e|e.provisional).unwrap().at=Instant::now()-Duration::from_secs(301);
        s["video_id"]=json!("01234567890");lane.invalidate("01234567890",&mut s);lane.confirm_current("01234567890",&mut s);
        assert_eq!(s["title"],"");assert!(lane.can_start());
        let(mut lane,mut s)=next_fixture();lane.observe_upnext("01234567890",&s,true,None);let tx=lane.test_next_pending().unwrap();
        tx.send(Reply(json!({"title":"Provisional"}),1)).map_err(|_|()).unwrap();lane.poll_next(&s);
        s["video_id"]=json!("01234567890");lane.invalidate("01234567890",&mut s);
        let foreground=lane.test_pending();lane.confirm_current("01234567890",&mut s);
        assert_eq!(s["title"],"");foreground.send(Reply(json!({"title":"Real"}),2)).map_err(|_|()).unwrap();lane.poll(&mut s);
        assert_eq!(s["title"],"Real");assert!(!lane.cache.iter().any(|e|e.provisional));
        let(mut lane,s)=next_fixture();
        lane.remember("01234567890",json!({"title":"B"}),Instant::now());
        lane.remember("ABCDEFGHIJK",json!({"title":"C"}),Instant::now());
        assert_eq!(lane.cache.len(),MAX_RECORDS);lane.observe_upnext("ZYXWVUTSRQP",&s,true,None);
        assert!(lane.next_target.is_none()&&lane.cache.len()==MAX_RECORDS);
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
