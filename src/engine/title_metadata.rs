// Display-only title/author lookup. Independent of segment policy, backoff
// and automation decisions. One current request per TV, plus one optional
// speculative request across the whole process.
use serde_json::{json,Value};
use std::{sync::{Arc,mpsc,Mutex,atomic::{AtomicBool,Ordering}},time::{Duration,Instant},thread};

const RETRY:Duration=Duration::from_secs(30);
const DISPLAY_TTL:Duration=Duration::from_secs(300);
const PREFETCH_INTERVAL:Duration=Duration::from_secs(3);
const GLOBAL_INTERVAL:Duration=Duration::from_secs(1);
const MAX_RECENT_ADMISSIONS:usize=8;
const MAX_DISPLAY_BODY:usize=16*1024;
const MAX_RECORDS:usize=3;
// Speculative work is process-wide, not one additional remote request per TV.
static PREFETCH_ACTIVE:AtomicBool=AtomicBool::new(false);
static PREFETCH_LAST:Mutex<Option<Instant>>=Mutex::new(None);
fn reserve_interval(last:&Mutex<Option<Instant>>,now:Instant)->bool{
    // A contended global admission is optional: never block a player tick.
    let Ok(mut guard)=last.try_lock()else{return false;};
    if guard.is_some_and(|t|now.saturating_duration_since(t)<GLOBAL_INTERVAL){return false;}
    *guard=Some(now);true
}
struct PrefetchPermit<'a>(&'a AtomicBool);
impl<'a> PrefetchPermit<'a>{
    fn try_get(flag:&'a AtomicBool)->Option<Self>{
        flag.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).ok().map(|_|Self(flag))
    }
}
impl Drop for PrefetchPermit<'_>{fn drop(&mut self){self.0.store(false,Ordering::Release);}}
struct Cached {id:String,meta:Option<Value>,at:Instant,hint_until:Option<Instant>}
impl Cached{
    fn fresh(&self)->bool{self.hint_until.is_none_or(|until|Instant::now()<until)&&self.at.elapsed()<if self.meta.is_some(){DISPLAY_TTL}else{RETRY}}
}
pub(super) struct Reply(pub Value,pub u64);
// Exactly one outcome per raw receiver hint. Bound means associated with a
// known context, not a network admission; all counters saturate independently.
pub(super) enum HintReason{Bound,MissingOrEmpty,NonString,InvalidId,SameCurrent,Disconnected,ContextUnbound}
const HINT_DIAG_KEYS:[&str;12]=["seen","bound","dispatched","completed","promoted","cancelled",
    "raw_missing_or_empty","raw_non_string","raw_invalid_id","same_current","disconnected","context_unbound"];
struct Request { generation:u64,id:String,rx:mpsc::Receiver<Reply>,hint_until:Option<Instant> }
struct Job(Arc<AtomicBool>);
impl Drop for Job {fn drop(&mut self){self.0.store(false,Ordering::Release);}}

pub(super) struct Lane {
    generation:u64,id:String,since:Instant,retry:Instant,complete:bool,
    request:Option<Request>,in_flight:Option<Arc<AtomicBool>>,
    prefetch_enabled:bool,cache:Vec<Cached>,previous_id:String,
    targets:Vec<String>,attempted:Vec<String>,recent:Vec<(String,Instant)>,next_prefetch:Instant,
    hint_only:bool,hint_admitted:bool,hint_until:Option<Instant>,
    hint_diag:[u32;HINT_DIAG_KEYS.len()],
    prefetch:Option<Request>,prefetch_in_flight:Option<Arc<AtomicBool>>,
    #[cfg(any(test,feature="handoff-runtime"))] prefetch_task:Option<super::teardown_trial::Cancel>,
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
// Cap speculative response allocation/parsing. The existing current title
// path stays unchanged, including when prefetch is disabled.
fn append_display_body(body:&mut Vec<u8>,chunk:&[u8])->super::net::Result<()>{
    if chunk.len()>MAX_DISPLAY_BODY.saturating_sub(body.len()){return Err("title body oversized".into());}
    body.extend_from_slice(chunk);Ok(())
}
fn fetch_prefetch_display(id:&str)->Value{
    if !valid_id(id){return Value::Null;}
    let mut body=Vec::new();
    if super::net::request(&format!("https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}&format=json"),None,false,|v|append_display_body(&mut body,v)).is_err(){return Value::Null;}
    let raw=serde_json::from_slice::<Value>(&body).unwrap_or_default();
    display_meta(&raw)
}
fn millis(t:Instant)->u64{t.elapsed().as_millis().min(u64::MAX as u128) as u64}
pub(super) fn configured_prefetch(cfg:&Value)->bool{
    cfg.get("prefetch_video_metadata").and_then(Value::as_bool)==Some(true)
}
impl Lane {
    pub(super) fn new()->Self{
        let now=Instant::now();
        Self{generation:0,id:String::new(),since:now,retry:now,complete:false,request:None,in_flight:None,
            prefetch_enabled:false,cache:Vec::new(),previous_id:String::new(),targets:Vec::new(),attempted:Vec::new(),recent:Vec::new(),next_prefetch:now,
            hint_only:false,hint_admitted:false,hint_until:None,hint_diag:[0;HINT_DIAG_KEYS.len()],prefetch:None,prefetch_in_flight:None,
            #[cfg(any(test,feature="handoff-runtime"))] prefetch_task:None,
            #[cfg(any(test,feature="handoff-runtime"))] task:None}
    }
    pub(super) fn from_config(cfg:&Value)->Self{
        let mut lane=Self::new();
        // Portable generated config; absent, false or wrong type never enables.
        lane.set_prefetch_enabled(configured_prefetch(cfg));
        lane
    }
    pub(super) fn prefetch_enabled(&self)->bool{self.prefetch_enabled}
    pub(super) fn generation(&self)->u64{self.generation}
    fn bump_hint(&mut self,index:usize){self.hint_diag[index]=self.hint_diag[index].saturating_add(1);}
    pub(super) fn observe_hint(&mut self,reason:HintReason){
        if self.prefetch_enabled{
            self.bump_hint(0);
            self.bump_hint(match reason{
                HintReason::Bound=>1,HintReason::MissingOrEmpty=>6,HintReason::NonString=>7,
                HintReason::InvalidId=>8,HintReason::SameCurrent=>9,HintReason::Disconnected=>10,HintReason::ContextUnbound=>11,
            });
        }
    }
    /// Fixed-size per-worker aggregates; no IDs, titles or extra network work.
    pub(super) fn publish_hint_diagnostics(&self,s:&mut Value){
        if !self.prefetch_enabled{
            if let Some(o)=s.as_object_mut(){o.remove("title_prefetch_diagnostics");}
            return;
        }
        if HINT_DIAG_KEYS.iter().enumerate().all(|(i,k)|s["title_prefetch_diagnostics"][*k].as_u64()==Some(self.hint_diag[i] as u64)){return;}
        s["title_prefetch_diagnostics"]=Value::Object(HINT_DIAG_KEYS.iter().zip(self.hint_diag.iter())
            .map(|(key,count)|((*key).to_owned(),json!(count))).collect());
    }
    // Current runtime config is immutable for a Player, and ordinary config
    // reload replaces the worker. Keep disable semantics explicit in the lane.
    fn set_prefetch_enabled(&mut self,enabled:bool){
        if self.prefetch_enabled==enabled{return;}
        self.prefetch_enabled=enabled;
        if !enabled{
            self.cancel_prefetch();
            self.cache.clear();self.previous_id.clear();self.targets.clear();self.attempted.clear();self.recent.clear();
            self.next_prefetch=Instant::now();self.hint_only=false;self.hint_admitted=false;self.hint_until=None;
        }
    }
    pub(super) fn busy(&self)->bool {
        self.current_busy()||self.prefetch_busy()
    }
    fn current_busy(&self)->bool{
        self.request.is_some()||self.in_flight.as_ref().is_some_and(|a|a.load(Ordering::Acquire))||self.task_pending()
    }
    fn prefetch_busy(&self)->bool{
        self.prefetch.is_some()||self.prefetch_in_flight.as_ref().is_some_and(|a|a.load(Ordering::Acquire))||self.prefetch_task_pending()
    }
    fn prefetch_task_pending(&self)->bool{
        #[cfg(any(test,feature="handoff-runtime"))] {return self.prefetch_task.as_ref().is_some_and(|t|!t.joined());}
        #[cfg(not(any(test,feature="handoff-runtime")))] {false}
    }
    fn task_pending(&self)->bool{
        #[cfg(any(test,feature="handoff-runtime"))] {return self.task.as_ref().is_some_and(|t|!t.joined());}
        #[cfg(not(any(test,feature="handoff-runtime")))] {false}
    }
    // Cache retains only bounded display records (never control/segment or
    // receiver identity proof). A successful current title also warms Previous.
    fn remember(&mut self,id:&str,meta:Option<Value>){self.remember_until(id,meta,None);}
    fn remember_until(&mut self,id:&str,meta:Option<Value>,hint_until:Option<Instant>){
        if !self.prefetch_enabled||hint_until.is_some_and(|until|Instant::now()>=until){return;}
        self.cache.retain(|e|e.fresh()&&e.id!=id);
        if self.cache.len()>=MAX_RECORDS{
            let victim=self.cache.iter().position(|e|e.id!=self.id).unwrap_or(0);
            self.cache.remove(victim);
        }
        self.cache.push(Cached{id:id.into(),meta,at:Instant::now(),hint_until});
    }
    fn cache_hit(&self,id:&str)->Option<Value>{
        if !self.prefetch_enabled{return None;}
        self.cache.iter().find(|e|e.id==id&&e.fresh()).and_then(|e|e.meta.clone())
    }
    fn unconfirmed_hint(&self,id:&str)->bool{
        self.prefetch_enabled&&self.cache.iter().any(|e|e.id==id&&e.hint_until.is_some()&&e.meta.is_some()&&e.fresh())
    }
    /// Only a positive receiver report for this exact new current ID promotes
    /// a provisional hinted cache entry. Buffering/partial frames do not.
    pub(super) fn confirm_current_hint(&mut self,id:&str,s:&mut Value){
        if self.complete||self.id!=id||s["connection"]!="connected"||s["video_id"]!=id||!self.unconfirmed_hint(id){return;}
        if let Some(meta)=self.cache_hit(id){
            self.request=None;
            #[cfg(any(test,feature="handoff-runtime"))]
            if let Some(task)=self.task.as_ref(){task.stop();}
            self.apply_ready(s,&meta);self.remember(id,Some(meta));self.bump_hint(4);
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
    pub(super) fn cancel_prefetch(&mut self){
        if self.prefetch.take().is_some_and(|r|r.hint_until.is_some()){self.bump_hint(5);}
        #[cfg(any(test,feature="handoff-runtime"))]
        if let Some(task)=self.prefetch_task.as_ref(){task.stop();}
        // Drop the reply, but retain active/join tokens until the real worker exits.
    }
    pub(super) fn invalidate(&mut self,id:&str,s:&mut Value){
        self.cancel_prefetch();
        self.targets.clear();
        // Only a new confirmed current-video generation resets its two-fetch
        // budget; incidental queue changes cannot open more admissions.
        if self.id!=id||!valid_id(id){self.attempted.clear();self.hint_admitted=false;}
        self.hint_only=false;self.hint_until=None;
        if self.prefetch_enabled&&valid_id(id)&&s["connection"]=="connected"&&s["video_id"]==id{
            let previous=&self.id;
            self.cache.retain(|e|e.fresh()&&if e.hint_until.is_some(){
                // A provisional entry can cross exactly one transition, to
                // its own ID only; never preserve it as unconfirmed Previous.
                e.id==id&&e.id!=*previous
            }else{e.id==id||e.id==*previous});
            if previous!=id{self.previous_id=previous.clone();}
        }else{self.cache.clear();self.previous_id.clear();self.recent.clear();}
        let now=Instant::now();self.generation=self.generation.wrapping_add(1);self.id=id.into();
        self.since=now;self.retry=now;self.complete=false;
        // Old replies cannot paint or set the new video's retry. The
        // worker's terminal token stays retained until it really exits.
        self.request=None;
        s["title"]=json!("");s["author"]=json!("");
        #[cfg(any(test,feature="handoff-runtime"))]
        if let Some(task)=self.task.as_ref(){task.stop();}
        s["title_fetch_status"]=if valid_id(id){json!("queued")}else{Value::Null};
        for k in ["title_fetch_ms","title_queue_ms","title_ready_ms"]{s[k]=Value::Null;}
        // Only a confirmed new current ID can consume cached display metadata.
        if self.prefetch_enabled&&s["connection"]=="connected"&&s["video_id"]==id{
            if !self.unconfirmed_hint(id){if let Some(meta)=self.cache_hit(id){self.apply_ready(s,&meta);}}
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
                self.remember(&req.id,Some(display_meta(&meta)));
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
        if self.id!=id{self.invalidate(id,s);}
        self.poll(s);
        // Briefly defer an unnecessary current lookup during a partial
        // transition, but never starve the normal current metadata lane.
        if !self.can_start()||(self.unconfirmed_hint(id)&&self.since.elapsed()<PREFETCH_INTERVAL){return;}
        // Host fixtures explicitly inject deterministic replies; never
        // trigger external requests while running unit tests.
        if cfg!(test){return;}
        let(tx,rx)=mpsc::channel();let id=self.id.clone();let generation=self.generation;
        self.request=Some(Request{generation,id:id.clone(),rx,hint_until:None});
        s["title_fetch_status"]=json!("pending");s["title_queue_ms"]=json!(millis(self.since));s["title_fetch_ms"]=Value::Null;
        let active=Arc::new(AtomicBool::new(true));self.in_flight=Some(active.clone());
        let job=Job(active);
        let fetch=move |#[cfg(any(test,feature="handoff-runtime"))] stop:Option<super::teardown_trial::Cancel>|{
            let _job=job;
            #[cfg(any(test,feature="handoff-runtime"))]
            if stop.as_ref().is_some_and(|t|t.stopped()){return;}
            let at=Instant::now();
            // Exact pre-r23 current title path; prefetch never changes
            // its endpoint, body handling or local retry semantics.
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
    fn reap_prefetch(&mut self){
        #[cfg(any(test,feature="handoff-runtime"))]
        if self.prefetch_task.as_ref().is_some_and(|t|t.joined()){self.prefetch_task=None;}
        if self.prefetch_in_flight.as_ref().is_some_and(|t|!t.load(Ordering::Acquire)){self.prefetch_in_flight=None;}
    }
    fn poll_prefetch(&mut self){
        self.reap_prefetch();
        let Some(req)=self.prefetch.as_ref()else{return;};
        let result=match req.rx.try_recv(){
            Ok(v)=>Some(v),Err(mpsc::TryRecvError::Disconnected)=>None,
            Err(mpsc::TryRecvError::Empty)=>return,
        };
        let req=self.prefetch.take().unwrap();
        if req.generation!=self.generation||!self.targets.contains(&req.id){return;}
        let meta=result.and_then(|Reply(v,_)|bounded(&v["title"],2048).map(|_|display_meta(&v)));
        if req.hint_until.is_some_and(|until|Instant::now()<until)&&meta.is_some(){self.bump_hint(3);}
        self.remember_until(&req.id,meta,req.hint_until);
    }
    fn set_targets(&mut self,ids:&[&str]){self.set_targets_mode(ids,None);}
    fn set_targets_mode(&mut self,ids:&[&str],hint_until:Option<Instant>){
        let hint_only=hint_until.is_some();
        if !self.prefetch_enabled{return;}
        let mut targets:Vec<String>=Vec::new();
        for &id in ids.iter().take(if hint_only{1}else{2}){
            if valid_id(id)&&id!=self.id&&!targets.iter().any(|t|t==id){targets.push(id.to_owned());}
        }
        if targets==self.targets&&hint_only==self.hint_only{self.hint_until=hint_until;return;}
        if self.prefetch.as_ref().is_some_and(|r|!targets.contains(&r.id)){self.cancel_prefetch();}
        // Preserve attempted IDs and recent cooldown across transient target
        // lists, even when the queue becomes incomplete and cached rows drop.
        // Keep the current and verified adjacent cache only, not an unbounded
        // viewing history. A single receiver hint may keep the known previous cache.
        let current=&self.id;let previous=&self.previous_id;
        self.cache.retain(|e|e.fresh()&&(e.id==*current||
            (if targets.is_empty(){e.id==*previous}else{targets.contains(&e.id)||(hint_only&&e.id==*previous)})));
        self.targets=targets;self.hint_only=hint_only;self.hint_until=hint_until;
    }
    fn recent_admission(&mut self,id:&str){
        self.recent.retain(|(old,at)|old!=id&&at.elapsed()<RETRY);
        if self.recent.len()>=MAX_RECENT_ADMISSIONS{self.recent.remove(0);}
        self.recent.push((id.to_owned(),Instant::now()));
    }
    fn prefetch_candidate(&self)->Option<String>{
        if !self.prefetch_enabled||!self.complete||self.current_busy()||self.prefetch_busy()||
            self.attempted.len()>=2||(self.hint_only&&(self.hint_admitted||self.hint_until.is_none_or(|until|Instant::now()>=until)))||Instant::now()<self.next_prefetch{return None;}
        self.targets.iter().find(|id|!self.attempted.contains(id)&&
            !self.recent.iter().any(|(old,at)|old==*id&&at.elapsed()<RETRY)&&
            !self.cache.iter().any(|e|e.id==**id&&e.fresh())).cloned()
    }
    pub(super) fn prefetch_tick(&mut self,ids:&[&str],s:&Value,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        self.prefetch_tick_mode(ids,None,s,#[cfg(any(test,feature="handoff-runtime"))] group);
    }
    pub(super) fn prefetch_hint(&mut self,id:&str,observed:Instant,s:&Value,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        self.prefetch_tick_mode(&[id],Some(observed+DISPLAY_TTL),s,#[cfg(any(test,feature="handoff-runtime"))] group);
    }
    /// A changed/withdrawn receiver hint must not retain its unverified result.
    /// A complete verified queue remains independently authoritative.
    pub(super) fn discard_hint(&mut self){
        if self.hint_only{self.set_targets(&[]);}
        // A partial transition may have left hint_only=false, while the
        // cache entry itself is still provisional. Explicit receiver
        // withdrawal always revokes it, never ordinary confirmed metadata.
        self.cache.retain(|e|e.hint_until.is_none());
        // Queue verification can change target mode while the original
        // hinted request is still running; withdrawal revokes the origin.
        if self.prefetch.as_ref().is_some_and(|r|r.hint_until.is_some()){self.cancel_prefetch();}
    }
    /// A new valid raw hint for known partial/pending B may be its Next C,
    /// not a withdrawal of already-completed B from the previous generation.
    /// Keep ONLY a fresh completed provisional entry with exact B identity.
    /// In-flight hinted requests are always revoked; independent queue work
    /// retains its original verified behavior.
    pub(super) fn discard_hint_except_completed(&mut self,current:&str){
        if !self.unconfirmed_hint(current){self.discard_hint();return;}
        if self.hint_only{
            self.cancel_prefetch();self.targets.clear();self.hint_only=false;self.hint_until=None;
        }
        if self.prefetch.as_ref().is_some_and(|r|r.hint_until.is_some()){self.cancel_prefetch();}
        self.cache.retain(|e|e.hint_until.is_none()||(e.id==current&&e.fresh()&&e.meta.is_some()));
    }
    /// A temporary loss of main proof is not authorization to fetch. Retain
    /// only an already completed fresh hint across the transition; expiry
    /// and explicit withdrawal still discard it, with no new admission.
    pub(super) fn hold_completed_hint(&mut self)->bool{
        if !self.hint_only{return false;}
        self.cancel_prefetch();self.reap_prefetch();
        if self.cache.iter().any(|e|self.targets.contains(&e.id)&&e.hint_until.is_some()&&e.meta.is_some()&&e.fresh()){return true;}
        self.discard_hint();false
    }
    fn prefetch_tick_mode(&mut self,ids:&[&str],hint_until:Option<Instant>,s:&Value,
        #[cfg(any(test,feature="handoff-runtime"))] group:Option<&Arc<super::teardown_trial::TaskGroup>>){
        // Called after current display and all higher-priority action selection.
        // A speculative reply never receives mutable state and cannot publish.
        if !self.prefetch_enabled||s["connection"]!="connected"||s["video_id"]!=self.id||s["ad_active"]!=false{
            self.cancel_prefetch();self.reap_prefetch();return;
        }
        self.set_targets_mode(ids,hint_until);
        self.poll_prefetch();
        let Some(id)=self.prefetch_candidate()else{return;};
        if cfg!(test){return;}
        let Some(permit)=PrefetchPermit::try_get(&PREFETCH_ACTIVE)else{return;};
        if !reserve_interval(&PREFETCH_LAST,Instant::now()){return;}
        let(tx,rx)=mpsc::channel();let generation=self.generation;
        self.prefetch=Some(Request{generation,id:id.clone(),rx,hint_until});
        let active=Arc::new(AtomicBool::new(true));self.prefetch_in_flight=Some(active.clone());
        let job=Job(active);
        let target=id.clone();
        let fetch=move |#[cfg(any(test,feature="handoff-runtime"))] stop:Option<super::teardown_trial::Cancel>|{
            let _job=job;let _permit=permit;
            #[cfg(any(test,feature="handoff-runtime"))]
            if stop.as_ref().is_some_and(|t|t.stopped()){return;}
            let meta=fetch_prefetch_display(&target);
            #[cfg(any(test,feature="handoff-runtime"))]
            if stop.as_ref().is_some_and(|t|t.stopped()){return;}
            let _=tx.send(Reply(meta,0));
        };
        // Extra process work retains more headroom than the current title lane.
        // If saturated, the current title is still independently admissible.
        #[cfg(not(any(test,feature="handoff-runtime")))]
        let admitted=thread::Builder::new().name("title-prefetch".into()).spawn(fetch).is_ok();
        #[cfg(any(test,feature="handoff-runtime"))]
        let admitted=if let Some(group)=group{
            let child=group.clone();
            match group.spawn_optional("title-prefetch",4,move |stop|{
                let _scope=super::net::trial_scope(child,Some(stop.clone()));fetch(Some(stop));
            }){
                Ok(task)=>{self.prefetch_task=Some(task);true},
                Err(_)=>false,
            }
        }else{thread::Builder::new().name("title-prefetch".into()).spawn(move ||fetch(None)).is_ok()};
        // Failed admission is not a network failure; defer without hot polling.
        self.next_prefetch=Instant::now()+PREFETCH_INTERVAL;
        if admitted{if hint_until.is_some(){self.hint_admitted=true;self.bump_hint(2);}self.recent_admission(&id);self.attempted.push(id);}else{self.prefetch=None;}
    }
    #[cfg(test)]
    pub(super) fn test_prefetch_pending(&mut self,id:&str)->mpsc::Sender<Reply>{
        let(tx,rx)=mpsc::channel();self.prefetch=Some(Request{generation:self.generation,id:id.into(),rx,hint_until:self.hint_until});
        if !self.attempted.iter().any(|v|v==id){self.attempted.push(id.into());}
        if self.hint_only{self.hint_admitted=true;self.bump_hint(2);}
        self.recent_admission(id);tx
    }
    #[cfg(test)]
    pub(super) fn test_candidate(&self)->Option<String>{self.prefetch_candidate()}
    #[cfg(test)]
    pub(super) fn test_pending(&mut self)->mpsc::Sender<Reply>{
        let(tx,rx)=mpsc::channel();self.request=Some(Request{generation:self.generation,id:self.id.clone(),rx,hint_until:None});tx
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
        let(tx,rx)=mpsc::channel();lane.request=Some(Request{generation:old,id:"abcdefghijk".into(),rx,hint_until:None});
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
    fn ready(lane:&mut Lane,s:&mut Value,id:&str,title:&str){
        lane.set_prefetch_enabled(true);
        lane.invalidate(id,s);let tx=lane.test_pending();
        tx.send(Reply(json!({"title":title,"author_name":"Fixture Author"}),10)).map_err(|_|()).unwrap();
        lane.poll(s);assert!(lane.complete);
    }
    #[test]fn next_prefetch_is_display_only_and_consumed_only_on_confirmed_id(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");s["segments"]=json!([{"start":1,"end":2}]);
        lane.set_targets(&["01234567890","ABCDEFGHIJK"]);
        let tx=lane.test_prefetch_pending("01234567890");
        tx.send(Reply(json!({"title":"Next","author_name":"Next Channel"}),20)).map_err(|_|()).unwrap();
        let before=s.clone();lane.prefetch_tick(&["01234567890","ABCDEFGHIJK"],&s,None);
        assert_eq!(s,before,"speculative completion never paints state");
        assert_eq!(lane.cache_hit("01234567890").unwrap()["title"],"Next");
        s=state("01234567890");lane.invalidate("01234567890",&mut s);
        assert_eq!(s["title"],"Next");assert_eq!(s["author"],"Next Channel");
        assert_eq!(s["title_fetch_status"],"ready");assert!(s["title_fetch_ms"].is_null());
        assert!(lane.complete);assert!(!lane.can_start());
        s=state("abcdefghijk");lane.invalidate("abcdefghijk",&mut s);
        assert_eq!(s["title"],"Current");assert!(!lane.can_start(),"Previous was already a current title");
    }
    #[test]fn hinted_next_preserves_previous_and_only_exact_id_reuses_display(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");
        ready(&mut lane,&mut s,"abcdefghijk","Previous");
        s=state("01234567890");ready(&mut lane,&mut s,"01234567890","Current");
        s["ad_active"]=json!(false);
        lane.prefetch_hint("ABCDEFGHIJK",Instant::now(),&s,None);
        assert_eq!(lane.prefetch_candidate().as_deref(),Some("ABCDEFGHIJK"));
        assert_eq!(lane.cache_hit("abcdefghijk").unwrap()["title"],"Previous");
        let tx=lane.test_prefetch_pending("ABCDEFGHIJK");
        tx.send(Reply(json!({"title":"Hinted","author_name":"Hint Author"}),10)).map_err(|_|()).unwrap();
        let before=s.clone();lane.prefetch_hint("ABCDEFGHIJK",Instant::now(),&s,None);assert_eq!(s,before);
        assert!(lane.prefetch_candidate().is_none());
        s=state("ABCDEFGHIJK");lane.invalidate("ABCDEFGHIJK",&mut s);
        assert_eq!(s["title"],"");lane.confirm_current_hint("ABCDEFGHIJK",&mut s);
        assert_eq!(s["title"],"Hinted");assert_eq!(s["author"],"Hint Author");assert!(s["title_fetch_ms"].is_null());
        s=state("01234567890");lane.invalidate("01234567890",&mut s);assert_eq!(s["title"],"Current");
    }
    #[test]fn hinted_cache_deadline_survives_proof_reset_and_unconfirmed_other_generation_never_reuses(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.prefetch_hint("01234567890",Instant::now(),&s,None);
        let tx=lane.test_prefetch_pending("01234567890");
        tx.send(Reply(json!({"title":"Hinted"}),1)).map_err(|_|()).unwrap();lane.poll_prefetch();
        lane.cancel_prefetch(); // ad/buffering/pending navigation drops private proof independently
        lane.cache.iter_mut().find(|e|e.id=="01234567890").unwrap().hint_until=Some(Instant::now()-Duration::from_secs(1));
        assert!(lane.cache_hit("01234567890").is_none());
        s=state("01234567890");lane.invalidate("01234567890",&mut s);lane.confirm_current_hint("01234567890",&mut s);
        assert_eq!(s["title"],"");assert!(lane.can_start());

        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.prefetch_hint("01234567890",Instant::now(),&s,None);
        let tx=lane.test_prefetch_pending("01234567890");
        tx.send(Reply(json!({"title":"Hinted"}),1)).map_err(|_|()).unwrap();lane.poll_prefetch();
        s=state("01234567890");lane.invalidate("01234567890",&mut s);
        assert_eq!(s["title"],""); // partial state only
        s=state("ABCDEFGHIJK");lane.invalidate("ABCDEFGHIJK",&mut s);lane.confirm_current_hint("ABCDEFGHIJK",&mut s);
        s=state("01234567890");lane.invalidate("01234567890",&mut s);lane.confirm_current_hint("01234567890",&mut s);
        assert_eq!(s["title"],"","unconfirmed previous generation cannot retain hinted cache");
    }
    #[test]fn hint_change_discards_stale_reply_and_cannot_overrun_single_hint_budget(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.prefetch_hint("01234567890",Instant::now(),&s,None);
        let tx=lane.test_prefetch_pending("01234567890");
        lane.discard_hint();assert!(tx.send(Reply(json!({"title":"Obsolete"}),1)).is_err());
        lane.prefetch_hint("ABCDEFGHIJK",Instant::now(),&s,None);assert!(lane.prefetch_candidate().is_none());
        assert!(lane.cache_hit("01234567890").is_none());
        lane.set_targets(&["ABCDEFGHIJK"]);assert_eq!(lane.prefetch_candidate().as_deref(),Some("ABCDEFGHIJK"),"verified full queue retains two-fetch budget");
        let tx=lane.test_prefetch_pending("ABCDEFGHIJK");tx.send(Reply(json!({"title":"Verified"}),1)).map_err(|_|()).unwrap();lane.poll_prefetch();
        lane.set_targets(&["ZYXWVUTSRQP"]);assert!(lane.prefetch_candidate().is_none());
        s=state("other123456");lane.invalidate("other123456",&mut s);assert_eq!(s["title"],"");
    }
    #[test]fn withdrawal_cancels_hint_origin_even_if_full_queue_now_contains_same_target(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.prefetch_hint("01234567890",Instant::now(),&s,None);
        let tx=lane.test_prefetch_pending("01234567890");
        lane.set_targets(&["01234567890"]);assert!(!lane.hint_only);
        lane.discard_hint();
        assert!(tx.send(Reply(json!({"title":"Withdrawn"}),1)).is_err());
        assert!(lane.cache_hit("01234567890").is_none());
        assert!(lane.prefetch_candidate().is_none(),"no duplicate admission after withdrawal");

        lane.set_targets(&["ABCDEFGHIJK"]);
        let tx=lane.test_prefetch_pending("ABCDEFGHIJK"); // independent complete queue origin
        lane.discard_hint();assert!(tx.send(Reply(json!({"title":"Verified"}),1)).is_ok());
        lane.poll_prefetch();assert_eq!(lane.cache_hit("ABCDEFGHIJK").unwrap()["title"],"Verified");
    }
    #[test]fn hint_diagnostics_saturate_and_are_fixed_numeric_no_ids(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");
        lane.observe_hint(HintReason::Bound);lane.publish_hint_diagnostics(&mut s);
        assert!(s.get("title_prefetch_diagnostics").is_none());
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.hint_diag[0]=u32::MAX;lane.hint_diag[1]=u32::MAX;
        for i in 6..HINT_DIAG_KEYS.len(){lane.hint_diag[i]=u32::MAX;}
        for reason in [HintReason::Bound,HintReason::MissingOrEmpty,HintReason::NonString,HintReason::InvalidId,
            HintReason::SameCurrent,HintReason::Disconnected,HintReason::ContextUnbound]{lane.observe_hint(reason);}
        s["ad_active"]=json!(false);
        lane.prefetch_hint("01234567890",Instant::now(),&s,None);
        let tx=lane.test_prefetch_pending("01234567890");
        tx.send(Reply(json!({"title":"Next"}),1)).map_err(|_|()).unwrap();lane.poll_prefetch();
        s=state("01234567890");lane.invalidate("01234567890",&mut s);lane.confirm_current_hint("01234567890",&mut s);
        lane.publish_hint_diagnostics(&mut s);
        assert_eq!(s["title_prefetch_diagnostics"],json!({"seen":u32::MAX,"bound":u32::MAX,"dispatched":1,"completed":1,"promoted":1,"cancelled":0,
            "raw_missing_or_empty":u32::MAX,"raw_non_string":u32::MAX,"raw_invalid_id":u32::MAX,
            "same_current":u32::MAX,"disconnected":u32::MAX,"context_unbound":u32::MAX}));
        lane.set_prefetch_enabled(false);lane.publish_hint_diagnostics(&mut s);assert!(s.get("title_prefetch_diagnostics").is_none());
    }
    #[test]fn invalid_and_disabled_hint_never_admit(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        for id in ["bad","abcdefghijk",""]{lane.prefetch_hint(id,Instant::now(),&s,None);assert!(lane.prefetch_candidate().is_none());}
        lane.set_prefetch_enabled(false);lane.prefetch_hint("01234567890",Instant::now(),&s,None);
        assert!(lane.prefetch_candidate().is_none()&&lane.targets.is_empty());
    }
    #[test]fn warm_title_has_no_current_fetch_wait_while_cold_waits_for_reply(){
        let mut cold=Lane::new();let mut c=state("01234567890");
        cold.invalidate("01234567890",&mut c);let tx=cold.test_pending();
        cold.poll(&mut c);assert_eq!(c["title"],"");assert_ne!(c["title_fetch_status"],"ready");
        // Deterministic simulated endpoint lag, not a wall-clock benchmark.
        cold.since=Instant::now()-Duration::from_millis(1000);
        tx.send(Reply(json!({"title":"Next"}),800)).map_err(|_|()).unwrap();cold.poll(&mut c);
        assert_eq!(c["title_fetch_ms"],800);assert!(c["title_ready_ms"].as_u64().unwrap()>=1000);
        let mut warm=Lane::new();let mut w=state("abcdefghijk");
        ready(&mut warm,&mut w,"abcdefghijk","Current");
        warm.remember("01234567890",Some(json!({"title":"Next"})));
        w=state("01234567890");warm.invalidate("01234567890",&mut w);
        assert_eq!(w["title"],"Next");assert_eq!(w["title_fetch_status"],"ready");
        assert!(w["title_fetch_ms"].is_null());assert!(!warm.can_start());
    }
    #[test]fn unknown_queue_keeps_at_most_current_and_previous_confirmed_metadata(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");ready(&mut lane,&mut s,"abcdefghijk","A");
        s=state("01234567890");ready(&mut lane,&mut s,"01234567890","B");
        lane.set_targets(&["abcdefghijk","ABCDEFGHIJK"]);
        lane.remember("ABCDEFGHIJK",Some(json!({"title":"Speculative"})));
        lane.set_targets(&[]);
        assert_eq!(lane.cache.len(),2);
        assert!(lane.cache_hit("abcdefghijk").is_some()&&lane.cache_hit("01234567890").is_some());
        assert!(lane.cache_hit("ABCDEFGHIJK").is_none());assert!(lane.prefetch_candidate().is_none());
    }
    #[test]fn failed_or_expired_prefetch_never_blocks_confirmed_current_title(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");lane.set_targets(&["01234567890"]);
        let tx=lane.test_prefetch_pending("01234567890");
        tx.send(Reply(json!({}),1)).map_err(|_|()).unwrap();lane.poll_prefetch();
        assert!(lane.cache_hit("01234567890").is_none());assert!(lane.prefetch_candidate().is_none());
        assert!(lane.cache.iter().find(|e|e.id=="01234567890").unwrap().fresh());
        lane.cache.iter_mut().find(|e|e.id=="01234567890").unwrap().at=Instant::now()-RETRY;
        assert!(!lane.cache.iter().find(|e|e.id=="01234567890").unwrap().fresh());
        assert!(lane.prefetch_candidate().is_none(),"no repeated background request on same queue");
        lane.remember("01234567890",Some(json!({"title":"Stale"})));
        lane.cache.iter_mut().find(|e|e.id=="01234567890").unwrap().at=Instant::now()-DISPLAY_TTL;
        s=state("01234567890");lane.invalidate("01234567890",&mut s);
        assert_eq!(s["title"],"");assert!(lane.can_start(),"cache miss uses ordinary current title lane");
    }
    #[test]fn queue_replacement_and_reset_drop_pending_reply_and_cache(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
        ready(&mut lane,&mut s,"abcdefghijk","Current");lane.set_targets(&["01234567890"]);
        let old=lane.test_prefetch_pending("01234567890");
        lane.set_targets(&["ABCDEFGHIJK"]);
        assert!(old.send(Reply(json!({"title":"Stale"}),0)).is_err());
        assert!(lane.cache_hit("01234567890").is_none());
        let next=lane.test_prefetch_pending("ABCDEFGHIJK");
        lane.invalidate("",&mut s);
        assert!(next.send(Reply(json!({"title":"Stale"}),0)).is_err());
        assert!(lane.cache.is_empty());assert!(lane.targets.is_empty());
        let stale_generation=lane.generation.wrapping_sub(1);
        let(tx,rx)=mpsc::channel();lane.targets=vec!["ABCDEFGHIJK".into()];
        lane.prefetch=Some(Request{generation:stale_generation,id:"ABCDEFGHIJK".into(),rx,hint_until:None});
        tx.send(Reply(json!({"title":"Wrong generation"}),0)).map_err(|_|()).unwrap();
        lane.poll_prefetch();assert!(lane.cache_hit("ABCDEFGHIJK").is_none());
    }
    #[test]fn speculative_body_record_and_global_permit_bounds(){
        let mut body=Vec::new();assert!(append_display_body(&mut body,&vec![0;MAX_DISPLAY_BODY]).is_ok());
        assert!(append_display_body(&mut body,&[1]).is_err());assert_eq!(body.len(),MAX_DISPLAY_BODY);
        let local=AtomicBool::new(false);let one=PrefetchPermit::try_get(&local).unwrap();
        assert!(PrefetchPermit::try_get(&local).is_none());drop(one);assert!(PrefetchPermit::try_get(&local).is_some());
        let mut lane=Lane::new();let mut s=state("abcdefghijk");ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.set_targets(&["01234567890","ABCDEFGHIJK","ZYXWVUTSRQP"]);
        assert_eq!(lane.targets.len(),2);lane.remember("01234567890",Some(json!({"title":"next"})));
        lane.remember("ABCDEFGHIJK",Some(json!({"title":"prev"})));
        lane.remember("ZYXWVUTSRQP",Some(json!({"title":"other"})));
        assert_eq!(lane.cache.len(),MAX_RECORDS);assert!(lane.cache_hit("abcdefghijk").is_some());
    }
    #[test]fn speculative_task_retains_handoff_drain_but_not_current_title_admission(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");ready(&mut lane,&mut s,"abcdefghijk","Current");
        let group=super::super::teardown_trial::TaskGroup::new(6);
        let(finish,wait)=mpsc::channel();
        let token=group.spawn_optional("prefetch-test",4,move |cancel|{wait.recv().unwrap();assert!(cancel.stopped());}).unwrap();
        lane.prefetch_task=Some(token.clone());let tx=lane.test_prefetch_pending("01234567890");
        s=state("01234567890");lane.invalidate("01234567890",&mut s);
        assert!(tx.send(Reply(json!({"title":"Stale"}),0)).is_err());
        assert!(lane.busy(),"real speculative task remains part of handoff");
        assert!(lane.can_start(),"current title is not serialized with prefetch");
        finish.send(()).unwrap();let until=Instant::now()+Duration::from_secs(2);
        while !token.joined(){group.reap_finished();assert!(Instant::now()<until);thread::sleep(Duration::from_millis(2));}
        lane.reap_prefetch();assert!(lane.can_start());assert!(!lane.busy());
    }
    #[test]fn global_prefetch_requires_explicit_bool_true_and_off_preserves_cold_title(){
        for cfg in [json!({}),json!({"prefetch_video_metadata":false}),json!({"prefetch_video_metadata":"1"}),
            json!({"prefetch_video_metadata":1}),json!({"prefetch_video_metadata":null})]{
            let mut lane=Lane::from_config(&cfg);let mut s=state("abcdefghijk");s["ad_active"]=json!(false);
            assert!(!lane.prefetch_enabled());
            lane.invalidate("abcdefghijk",&mut s);let tx=lane.test_pending();
            tx.send(Reply(json!({"title":"Current"}),5)).map_err(|_|()).unwrap();lane.poll(&mut s);
            assert_eq!(s["title"],"Current");assert!(lane.cache.is_empty());
            lane.prefetch_tick(&["01234567890"],&s,None);
            assert!(lane.prefetch_candidate().is_none()&&lane.targets.is_empty()&&!lane.prefetch_busy());
            s=state("01234567890");lane.invalidate("01234567890",&mut s);
            s=state("abcdefghijk");lane.invalidate("abcdefghijk",&mut s);
            assert_eq!(s["title"],"");assert!(lane.can_start(),"off also disables newly added previous cache reuse");
        }
        assert!(Lane::from_config(&json!({"prefetch_video_metadata":true})).prefetch_enabled());
    }
    #[test]fn disabling_prefetch_clears_cache_and_pending_but_keeps_current_title(){
        let mut lane=Lane::from_config(&json!({"prefetch_video_metadata":true}));let mut s=state("abcdefghijk");
        ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.set_targets(&["01234567890","ABCDEFGHIJK"]);
        lane.remember("01234567890",Some(json!({"title":"Next"})));
        let tx=lane.test_prefetch_pending("ABCDEFGHIJK");
        let active=Arc::new(AtomicBool::new(true));let job=Job(active.clone());lane.prefetch_in_flight=Some(active);
        lane.set_prefetch_enabled(false);assert_eq!(s["title"],"Current");assert!(lane.complete);
        assert!(tx.send(Reply(json!({"title":"Stale"}),0)).is_err());
        assert!(lane.cache.is_empty()&&lane.targets.is_empty()&&lane.previous_id.is_empty());
        assert!(lane.busy(),"old work must drain even when feature disabled");drop(job);lane.reap_prefetch();
        s=state("01234567890");lane.invalidate("01234567890",&mut s);
        assert_eq!(s["title"],"");assert!(lane.can_start());
        lane.set_prefetch_enabled(true);assert!(lane.cache_hit("01234567890").is_none());
    }
    #[test]fn transient_queue_and_rapid_generation_cannot_reopen_admission_budget(){
        let mut lane=Lane::new();let mut s=state("abcdefghijk");ready(&mut lane,&mut s,"abcdefghijk","Current");
        lane.set_targets(&["01234567890"]);assert_eq!(lane.prefetch_candidate().as_deref(),Some("01234567890"));
        let tx=lane.test_prefetch_pending("01234567890");
        tx.send(Reply(Value::Null,0)).map_err(|_|()).unwrap();lane.poll_prefetch();
        lane.set_targets(&[]);lane.set_targets(&["01234567890"]);assert!(lane.prefetch_candidate().is_none());
        lane.set_targets(&["ABCDEFGHIJK"]);assert_eq!(lane.prefetch_candidate().as_deref(),Some("ABCDEFGHIJK"));
        let tx=lane.test_prefetch_pending("ABCDEFGHIJK");
        tx.send(Reply(Value::Null,0)).map_err(|_|()).unwrap();lane.poll_prefetch();
        lane.set_targets(&["01234567890"]);assert!(lane.prefetch_candidate().is_none());
        lane.set_targets(&["ZYXWVUTSRQP"]);assert!(lane.prefetch_candidate().is_none(),"max two per confirmed current ID even on new target");
        lane.next_prefetch=Instant::now()+PREFETCH_INTERVAL;
        s=state("ZYXWVUTSRQP");ready(&mut lane,&mut s,"ZYXWVUTSRQP","Changed");
        assert!(lane.attempted.is_empty());lane.set_targets(&["01234567890","LMNOPQRSTUV"]);
        assert!(lane.prefetch_candidate().is_none(),"cross-generation rate window retained");
        lane.next_prefetch=Instant::now();assert_eq!(lane.prefetch_candidate().as_deref(),Some("LMNOPQRSTUV"),"prior target cooldown survived generation");
        // A separate deterministic process-wide rate gate complements the
        // one-inflight permit; no wall-clock or external endpoint needed.
        let last=Mutex::new(None);let now=Instant::now();assert!(reserve_interval(&last,now));
        assert!(!reserve_interval(&last,now));assert!(reserve_interval(&last,now+GLOBAL_INTERVAL));
        lane.invalidate("",&mut s);assert!(lane.recent.is_empty(),"no retained viewing history across disconnect");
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
