// SPDX-License-Identifier: GPL-3.0-or-later
//! Privacy-bounded TV event shape diagnostic (debug.events IPC).
//! Explicit same-UID local capture only: 60 s window, 256 events seen,
//! last 32 sanitized shape records retained. No raw values, no token,
//! no disk log, no upload, and no automatic survey/Premium dismissal:
//! dismissal stays disabled until receiver controls are verified.
use openssl::{hash::MessageDigest,pkey::PKey,sign::Signer};
use serde_json::{json,Value};
use std::{collections::VecDeque,time::{Duration,Instant}};
const LIMIT:usize=32;
const MAX_EVENTS:u16=256;
const WINDOW:Duration=Duration::from_secs(60);
// The non-playback names are hypotheses only, not confirmed Lounge events.
const EVENTS:&[&str]=&["adPlaying","onAdStateChange","nowPlaying","onStateChange","onVolumeChanged","onSurveyStateChange","surveyPlaying","onAdSurveyStateChange","onOverlayStateChange","onAdOverlayStateChange","onVoteStateChange","onPremiumOfferStateChange"];
const FIELDS:&[&str]=&["state","adState","isSkippable","isSkipEnabled","isDismissEnabled","canDismiss","canSkip","isSurvey","isVote","surveyState","overlayType","actionType","overlay"];
struct Entry{ordinal:u16,event:String,fields:Vec<(&'static str,&'static str)>}
#[derive(Default)]
pub struct Diagnostic{until:Option<Instant>,last:Option<Instant>,key:[u8;32],count:u16,ring:VecDeque<Entry>}
impl Diagnostic {
    pub fn stop(&mut self){self.until=None;self.last=None;self.key.fill(0);self.count=0;self.ring.clear();}
    pub fn start(&mut self,now:Instant)->Result<(),Box<dyn std::error::Error>>{
        self.stop();
        let until=now.checked_add(WINDOW).ok_or("capture monotonic deadline overflow")?;
        let mut key=[0;32];openssl::rand::rand_bytes(&mut key)?;
        self.until=Some(until);self.last=Some(now);self.key=key;Ok(())
    }
    fn valid(&mut self,now:Instant)->bool {
        if self.until.is_none_or(|d|now>=d)||self.last.is_some_and(|t|now<t){self.stop();return false;}
        self.last=Some(now);true
    }
    fn event_label(&self,name:&str)->String {
        if let Some(v)=EVENTS.iter().find(|&&n|n==name){return (*v).into();}
        if name.is_empty()||name.len()>64||!name.bytes().all(|b|b.is_ascii_alphabetic()||b==b'_'||b==b'-'){return "other".into();}
        let result=(||{let pk=PKey::hmac(&self.key)?;let mut s=Signer::new(MessageDigest::sha256(),&pk)?;s.update(name.as_bytes())?;s.sign_to_vec()})().ok();
        result.filter(|r|r.len()>=8).map(|r|format!("unknown:{}",r[..8].iter().map(|b|format!("{b:02x}")).collect::<String>())).unwrap_or_else(||"other".into())
    }
    pub fn observe(&mut self,name:&str,payload:&Value,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS{return;}
        self.count+=1;
        let event=self.event_label(name);
        let fields=FIELDS.iter().filter_map(|&k|payload.as_object()?.get(k).map(|v|(k,match v{Value::Null=>"null",Value::Bool(_)=>"bool",Value::Number(_)=>"number",Value::String(_)=>"string",Value::Array(_)=>"array",Value::Object(_)=>"object"}))).collect();
        if self.ring.len()==LIMIT{self.ring.pop_front();}
        self.ring.push_back(Entry{ordinal:self.count,event,fields});
    }
    pub fn snapshot(&mut self,now:Instant)->Value{
        let active=self.valid(now)&&self.count<MAX_EVENTS;
        json!({"active":active,"records":self.ring.iter().map(|e|json!({"ordinal":e.ordinal,"event":e.event,"fields":e.fields.iter().map(|(k,t)|json!({"name":k,"type":t})).collect::<Vec<_>>() })).collect::<Vec<_>>()})
    }
}
#[cfg(test)] mod tests {
    use super::*;
    #[test] fn off_expired_and_reset(){let t=Instant::now();let mut d=Diagnostic::default();d.observe("adPlaying",&json!({"state":13}),t);assert_eq!(d.snapshot(t),json!({"active":false,"records":[]}));d.start(t).unwrap();d.observe("adPlaying",&json!({"state":13}),t);assert_eq!(d.snapshot(t)["records"].as_array().unwrap().len(),1);assert_eq!(d.snapshot(t+WINDOW),json!({"active":false,"records":[]}));d.start(t+WINDOW).unwrap();d.stop();assert_eq!(d.snapshot(t+WINDOW)["records"],json!([]));}
    #[test] fn safe_types_never_values_or_nested_names(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();let p=json!({"state":424242,"isSkipEnabled":true,"adState":null,"overlay":{"secretNestedName":"PRIVATE-QUESTION"},"surveyState":["PRIVATE-ANSWER"],"overlayType":"PRIVATE-VALUE","videoId":"PRIVATE-ID","question":"PRIVATE-QUESTION","PRIVATE-KEY":"PRIVATE-ACCOUNT"});d.observe("onAdStateChange",&p,t);let v=d.snapshot(t);assert_eq!(v["records"][0]["event"],"onAdStateChange");assert_eq!(v["records"][0]["fields"],json!([{"name":"state","type":"number"},{"name":"adState","type":"null"},{"name":"isSkipEnabled","type":"bool"},{"name":"surveyState","type":"array"},{"name":"overlayType","type":"string"},{"name":"overlay","type":"object"}]));let txt=v.to_string();for secret in ["424242","PRIVATE-","secretNestedName","videoId","question"]{assert!(!txt.contains(secret),"leaked {secret}");}}
    #[test] fn unknown_names_keyed_and_bounded(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();d.observe("unknownSurveyThing",&Value::Null,t);d.observe("unknownSurveyThing",&Value::Null,t);d.observe("someone@example.com",&Value::Null,t);d.observe(&"a".repeat(65),&Value::Null,t);let v=d.snapshot(t);let r=v["records"].as_array().unwrap();let digest=r[0]["event"].as_str().unwrap().to_owned();assert!(digest.starts_with("unknown:")&&digest.len()==24);assert_eq!(r[1]["event"],digest);assert_eq!(r[2]["event"],"other");assert_eq!(r[3]["event"],"other");assert!(!v.to_string().contains("unknownSurveyThing"));d.start(t).unwrap();d.observe("unknownSurveyThing",&Value::Null,t);assert_ne!(d.snapshot(t)["records"][0]["event"],digest);}
    #[test] fn ring_and_capture_caps(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();for _ in 0..300{d.observe("nowPlaying",&json!({"state":1}),t);}let v=d.snapshot(t);let r=v["records"].as_array().unwrap();assert_eq!(v["active"],false);assert_eq!(r.len(),32);assert_eq!(r[0]["ordinal"],225);assert_eq!(r[31]["ordinal"],256);}
    #[test] fn backwards_time_clears(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();d.observe("adPlaying",&Value::Null,t+Duration::from_secs(2));assert_eq!(d.snapshot(t+Duration::from_secs(1)),json!({"active":false,"records":[]}));}
}

mod runtime {
    use super::*;
    use std::sync::{Arc,Mutex,Weak};
    #[derive(Default)]
    pub struct Capture { generation:u64,current:Option<u64>,live:bool,ring:Diagnostic }
    pub type Handle=Arc<Mutex<Capture>>;
    #[derive(Clone,Copy,Debug,Eq,PartialEq)]
    pub enum CaptureError{Offline,Busy,Internal}
    impl Capture {
        pub fn invalidate(&mut self){self.current=None;self.live=false;self.ring.stop();}
        pub fn start(&mut self)->Result<Value,CaptureError>{
            if !self.live||self.current.is_none(){return Err(CaptureError::Offline)}
            let now=Instant::now();if self.ring.valid(now){return Err(CaptureError::Busy)}
            self.ring.start(now).map_err(|_|CaptureError::Internal)?;
            Ok(json!({"started":true,"window_seconds":60,"max_events":256,"retained_events":32}))
        }
        pub fn read(&mut self)->Value{self.ring.snapshot(Instant::now())}
        pub fn stop(&mut self)->Value{self.ring.stop();json!({"stopped":true})}
    }
    pub struct ReaderEpoch{handle:Handle,generation:u64}
    impl ReaderEpoch {
        pub fn begin(handle:Handle)->Option<Self>{let generation={let mut c=handle.lock().ok()?;c.invalidate();let next=c.generation.checked_add(1)?;c.generation=next;c.current=Some(next);next};Some(Self{handle,generation})}
        pub fn confirm(&self){if let Ok(mut c)=self.handle.lock(){if c.current==Some(self.generation){c.live=true;}}}
        pub fn observe(&self,name:&str,payload:&Value){
            if matches!(name,"c"|"S"|"loungeStatus"|"loungeScreenDisconnected"|"stop"){return;}
            if let Ok(mut c)=self.handle.lock(){if c.current==Some(self.generation)&&c.live{c.ring.observe(name,payload,Instant::now());}}
        }
    }
    impl Drop for ReaderEpoch{fn drop(&mut self){if let Ok(mut c)=self.handle.lock(){if c.current==Some(self.generation){c.invalidate();}}}}
    pub fn janitor(mut handles:Vec<Weak<Mutex<Capture>>>)->std::io::Result<()> {
        if handles.is_empty(){return Ok(())}
        std::thread::Builder::new().name("debug-event-expiry".into()).spawn(move||{while !handles.is_empty(){handles.retain(|h|if let Some(v)=h.upgrade(){if let Ok(mut c)=v.lock(){let _=c.ring.valid(Instant::now());}true}else{false});std::thread::sleep(Duration::from_millis(250));}})?;Ok(())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test] fn runtime_requires_current_epoch_and_clears(){
            let a=Handle::default();let b=Handle::default();
            assert_eq!(a.lock().unwrap().start(),Err(CaptureError::Offline));
            let one=ReaderEpoch::begin(a.clone()).unwrap();one.confirm();
            a.lock().unwrap().start().unwrap();assert_eq!(a.lock().unwrap().start(),Err(CaptureError::Busy));
            one.observe("onOverlayStateChange",&json!({"state":"secret","sensitive":"secret"}));
            assert_eq!(a.lock().unwrap().read()["records"].as_array().unwrap().len(),1);
            assert_eq!(b.lock().unwrap().read()["records"],json!([]));
            let two=ReaderEpoch::begin(a.clone()).unwrap();one.confirm();drop(one);
            assert_eq!(a.lock().unwrap().start(),Err(CaptureError::Offline));
            two.confirm();a.lock().unwrap().start().unwrap();two.observe("loungeStatus",&json!({"state":0}));
            assert_eq!(a.lock().unwrap().read()["records"],json!([]));drop(two);
            assert_eq!(a.lock().unwrap().start(),Err(CaptureError::Offline));
        }
        #[test] fn runtime_expiry_without_reads(){
            let h=Handle::default();let reader=ReaderEpoch::begin(h.clone()).unwrap();reader.confirm();h.lock().unwrap().start().unwrap();
            reader.observe("nowPlaying",&json!({"state":1}));
            h.lock().unwrap().ring.until=Some(Instant::now());janitor(vec![Arc::downgrade(&h)]).unwrap();
            let end=Instant::now()+Duration::from_secs(2);while h.lock().unwrap().ring.until.is_some()&&Instant::now()<end{std::thread::sleep(Duration::from_millis(20));}
            let c=h.lock().unwrap();assert!(c.ring.until.is_none());assert!(c.ring.ring.is_empty());
        }
    }
}
pub use runtime::{Capture,CaptureError,Handle,ReaderEpoch,janitor};
