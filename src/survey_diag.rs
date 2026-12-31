// SPDX-License-Identifier: GPL-3.0-or-later
//! Privacy-bounded TV event shape diagnostic (debug.events IPC).
//! Explicit same-UID local capture only: 60 s window, 256 events seen,
//! last 32 sanitized records retained. Only normalized bounded playback/ad/audio values; no raw strings, no token,
//! no disk log, no upload, and no automatic survey/Premium dismissal:
//! dismissal stays disabled until receiver controls are verified.
use openssl::{hash::MessageDigest,pkey::PKey,sign::Signer};
use serde_json::{json,Value};
use std::{collections::VecDeque,time::{Duration,Instant}};
const LIMIT:usize=32;
// Manual events keep their original ordinal and shared capture budget.
const MANUAL_LIMIT:usize=32;
const MAX_EVENTS:u16=256;
const WINDOW:Duration=Duration::from_secs(60);
// The non-playback names are hypotheses only, not confirmed Lounge events.
const EVENTS:&[&str]=&["adPlaying","onAdStateChange","nowPlaying","onStateChange","onVolumeChanged","onSurveyStateChange","surveyPlaying","onAdSurveyStateChange","onOverlayStateChange","onAdOverlayStateChange","onVoteStateChange","onPremiumOfferStateChange"];
const FIELDS:&[&str]=&["state","adState","isSkippable","isSkipEnabled","isDismissEnabled","canDismiss","canSkip","isSurvey","isVote","surveyState","overlayType","actionType","overlay","muted","volume","currentTime","duration","adCurrentTime","adDuration"];
// Values are never arbitrary JSON strings or recursively traversed objects.
// Match the actual receiver event and field, then normalize a strict primitive.
fn number(v:&Value)->Option<f64>{
    v.as_f64().or_else(||v.as_str().filter(|s|s.len()<=16 && !s.is_empty() && s.bytes().all(|b|b.is_ascii_digit()||b==b'-'||b==b'.')).and_then(|s|s.parse().ok())).filter(|n|n.is_finite())
}
fn flag(v:&Value)->Option<bool>{
    v.as_bool().or_else(||match v.as_str(){Some("true"|"1")=>Some(true),Some("false"|"0")=>Some(false),_=>match v.as_i64(){Some(1)=>Some(true),Some(0)=>Some(false),_=>None}})
}
fn safe_value(event:&str,field:&str,v:&Value)->Option<Value>{
    let playback=matches!(event,"nowPlaying"|"onStateChange"|"adPlaying"|"onAdStateChange");
    match field {
        "state"|"adState" if playback=>number(v).filter(|n|n.fract()==0.&&((-2. ..=5.).contains(n)||(1080. ..=1085.).contains(n))).map(|n|json!(n as i64)),
        "isSkippable"|"isSkipEnabled" if playback=>flag(v).map(|b|json!(b)),
        "muted" if event=="onVolumeChanged"=>flag(v).map(|b|json!(b)),
        "volume" if event=="onVolumeChanged"=>number(v).filter(|n|(0. ..=100.).contains(n)).map(|n|json!(n as i64)),
        "currentTime"|"duration"|"adCurrentTime"|"adDuration" if playback=>number(v).filter(|n|(0. ..=86400.).contains(n)).map(|n|json!((n*1000.).round()/1000.)),
        _=>None
    }
}
#[derive(Clone)]
struct Field{name:&'static str,kind:&'static str,value:Option<Value>}
#[derive(Clone)]
struct Entry{ordinal:u16,event:String,elapsed_ms:u64,fields:Vec<Field>,source:&'static str,confirmed:Option<bool>,inventory:Option<Value>}
const PHASES:&[&str]=&["attempt_started","auth_started","auth_accepted","availability_started","availability_confirmed","availability_not_confirmed","bind_started","bind_accepted","reader_opened","reader_confirmed","reader_closed","handshake_received","session_received","receiver_disconnected","retry_scheduled"];
const REASONS:&[&str]=&["offline","auth_error","network_error"];
// Local action names are fixed, not receiver strings or request values.
const MANUAL_ACTIONS:&[&str]=&["play","pause","next","previous","back10","forward10","skip_ad","volume","mute","seek","skip_segment","dpad","play_video","queue_add","queue_next","queue_remove","queue_move"];
pub fn manual_action(action:&str)->Option<&'static str>{MANUAL_ACTIONS.iter().copied().find(|&a|a==action)}
const MANUAL_PHASES:&[&str]=&["requested","accepted","rejected","dispatch_ready","not_dispatched","transport_delivered","transport_failed","receiver_confirmed","confirmation_unverified","confirmation_timeout","session_reset"];
const MANUAL_REASONS:&[&str]=&["INVALID_ARGUMENT","OFFLINE","PERMISSION_DENIED","BUSY","RESOURCE_LIMIT","CONFLICT","INTERNAL","NOT_FOUND","stale_request","state_changed","dispatch_validation","transport_error","confirmation_timeout","reader_changed","session_reset","transport_only"];
const SHAPE_KEYS:&[&str]=&["brand","model","manufacturer","os","osVersion","version","platform","deviceType","capabilities","features","clientName","clientVersion","appVersion"];
fn kind(v:&Value)->&'static str{match v{Value::Null=>"null",Value::Bool(_)=>"bool",Value::Number(_)=>"number",Value::String(_)=>"string",Value::Array(_)=>"array",Value::Object(_)=>"object"}}
struct Budget(usize);
impl std::io::Write for Budget{
    fn write(&mut self,b:&[u8])->std::io::Result<usize>{if b.len()>self.0{return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"metadata size"))}self.0-=b.len();Ok(b.len())}
    fn flush(&mut self)->std::io::Result<()>{Ok(())}
}
// Unlike Value's default JSON parser, this visitor rejects duplicate
// keys in encoded deviceInfo objects. Nothing from the raw object is
// retained after type inventory is built.
struct Unique(Value);
impl<'de> serde::Deserialize<'de> for Unique {
    fn deserialize<D:serde::Deserializer<'de>>(de:D)->Result<Self,D::Error>{
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor{
            type Value=Unique;
            fn expecting(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str("unique JSON fields")}
            fn visit_bool<E:serde::de::Error>(self,v:bool)->Result<Unique,E>{Ok(Unique(json!(v)))}
            fn visit_i64<E:serde::de::Error>(self,v:i64)->Result<Unique,E>{Ok(Unique(json!(v)))}
            fn visit_u64<E:serde::de::Error>(self,v:u64)->Result<Unique,E>{Ok(Unique(json!(v)))}
            fn visit_f64<E:serde::de::Error>(self,v:f64)->Result<Unique,E>{Ok(Unique(json!(v)))}
            fn visit_str<E:serde::de::Error>(self,v:&str)->Result<Unique,E>{Ok(Unique(json!(v)))}
            fn visit_unit<E:serde::de::Error>(self)->Result<Unique,E>{Ok(Unique(Value::Null))}
            fn visit_seq<A:serde::de::SeqAccess<'de>>(self,mut seq:A)->Result<Unique,A::Error>{
                let mut a=vec![];while let Some(Unique(v))=seq.next_element::<Unique>()?{a.push(v)}Ok(Unique(Value::Array(a)))
            }
            fn visit_map<M:serde::de::MapAccess<'de>>(self,mut map:M)->Result<Unique,M::Error>{
                let mut out=serde_json::Map::new();
                while let Some((k,Unique(v)))=map.next_entry::<String,Unique>()?{
                    if out.contains_key(&k){return Err(serde::de::Error::custom("duplicate metadata field"))}
                    out.insert(k,v);
                }
                Ok(Unique(Value::Object(out)))
            }
        }
        de.deserialize_any(Visitor)
    }
}
#[derive(Default)]
pub struct Diagnostic{until:Option<Instant>,last:Option<Instant>,key:[u8;32],count:u16,ring:VecDeque<Entry>,manual_ring:VecDeque<Entry>,last_inventory:Option<Value>,inventory_count:u8,last_telemetry:Option<Value>,last_audio_guard:Option<(&'static str,u8,bool)>}
impl Diagnostic {
    pub fn stop(&mut self){self.until=None;self.last=None;self.key.fill(0);self.count=0;self.ring.clear();self.manual_ring=VecDeque::new();self.last_inventory=None;self.inventory_count=0;self.last_telemetry=None;self.last_audio_guard=None;}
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
    fn push(&mut self,event:String,fields:Vec<Field>,source:&'static str,confirmed:Option<bool>,inventory:Option<Value>,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS{return;}
        self.count+=1;
        let elapsed_ms=self.until.and_then(|end|end.checked_sub(WINDOW)).and_then(|start|now.checked_duration_since(start)).map(|t|t.as_millis().min(60_000) as u64).unwrap_or(0);
        let entry=Entry{ordinal:self.count,event,elapsed_ms,fields,source,confirmed,inventory};
        if entry.event=="manual_control" && entry.source=="internal" {
            if self.manual_ring.len()==MANUAL_LIMIT{self.manual_ring.pop_front();}
            self.manual_ring.push_back(entry.clone());
        }
        if self.ring.len()==LIMIT{self.ring.pop_front();}
        self.ring.push_back(entry);
    }
    pub fn observe(&mut self,name:&str,payload:&Value,now:Instant){self.observe_receiver(name,payload,None,now);}
    fn observe_receiver(&mut self,name:&str,payload:&Value,confirmed:Option<bool>,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS{return;}
        let event=self.event_label(name);
        let fields=FIELDS.iter().filter_map(|&k|payload.as_object()?.get(k).map(|v|Field{name:k,kind:kind(v),value:safe_value(name,k,v)})).collect();
        self.push(event,fields,"receiver",confirmed,None,now);
    }
    fn phase(&mut self,event:&str,reason:Option<&str>,count:Option<u32>,wait:Option<u64>,now:Instant){
        if !self.valid(now)||!PHASES.contains(&event)||self.count>=MAX_EVENTS{return;}
        let mut fields=vec![];
        if let Some(r)=reason.filter(|r|REASONS.contains(r)){fields.push(Field{name:"reason",kind:"string",value:Some(json!(r))});}
        if let Some(n)=count{fields.push(Field{name:"retry_count",kind:"number",value:Some(json!(n))});}
        if let Some(n)=wait.filter(|n|*n<=60_000){fields.push(Field{name:"retry_in_ms",kind:"number",value:Some(json!(n))});}
        self.push(event.into(),fields,"internal",None,None,now);
    }
    fn command(&mut self,event:&str,group:&str,action:Option<&str>,muted:Option<bool>,ok:Option<bool>,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS||!["command_queued","command_transport_result"].contains(&event)||!["auto","auto_volume","manual"].contains(&group){return}
        let mut fields=vec![Field{name:"command_group",kind:"string",value:Some(json!(group))}];
        if let Some(a)=action{
            let safe=if ["skipAd","seekTo","setVolume","play","pause","next","previous","setPlaylist","stop"].contains(&a){a}else{"other"};
            fields.push(Field{name:"action",kind:"string",value:Some(json!(safe))});
            if safe=="setVolume"{if let Some(m)=muted{fields.push(Field{name:"requested_muted",kind:"bool",value:Some(json!(m))});}}
        }
        if let Some(v)=ok{fields.push(Field{name:"transport_ok",kind:"bool",value:Some(json!(v))});}
        self.push(event.into(),fields,"internal",None,None,now);
    }
    // Restore diagnostics are capture-only. Dedupe by decision/attempt/freshness,
    // not elapsed age, so a 60 s capture cannot be flooded by a blocked gate.
    fn audio_guard(&mut self,reason:&'static str,attempt:u8,fresh:bool,playback_age:Option<u64>,volume_age:Option<u64>,main_age:Option<u64>,now:Instant){
        const ALLOWED:&[&str]=&["control_in_flight","probe_in_flight","controller_or_command_blocked","shared_controller","unknown_or_unmuted","stale_volume","playback_or_roster_not_ready","suppressed","ready","awaiting_fresh_volume","retry_backoff","attempts_exhausted","dispatch_restore"];
        if !self.valid(now)||self.count>=MAX_EVENTS||!ALLOWED.contains(&reason)||attempt>4{return;}
        let key=(reason,attempt,fresh);
        if self.last_audio_guard==Some(key){return;}
        self.last_audio_guard=Some(key);
        let mut fields=vec![Field{name:"reason",kind:"string",value:Some(json!(reason))},
            Field{name:"restore_attempt",kind:"number",value:Some(json!(attempt))},
            Field{name:"fresh_volume_after_send",kind:"bool",value:Some(json!(fresh))}];
        for (name,age) in [("playback_age_ms",playback_age),("volume_age_ms",volume_age),("main_age_ms",main_age)]{
            if let Some(ms)=age.filter(|ms|*ms<=60_000){fields.push(Field{name,kind:"number",value:Some(json!(ms))});}
        }
        self.push("audio_restore_guard".into(),fields,"internal",None,None,now);
    }
    fn manual_control(&mut self,action:&str,phase:&str,reason:Option<&str>,duration:Option<u64>,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS||!MANUAL_PHASES.contains(&phase){return}
        let Some(action)=manual_action(action) else{return};
        let mut fields=vec![Field{name:"action",kind:"string",value:Some(json!(action))},Field{name:"manual_phase",kind:"string",value:Some(json!(phase))}];
        if let Some(r)=reason.filter(|r|MANUAL_REASONS.contains(r)){fields.push(Field{name:"reason",kind:"string",value:Some(json!(r))});}
        if let Some(ms)=duration.filter(|ms|*ms<=60_000){fields.push(Field{name:"command_elapsed_ms",kind:"number",value:Some(json!(ms))});}
        self.push("manual_control".into(),fields,"internal",None,None,now);
    }
    fn telemetry(&mut self,state:&Value,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS{return}
        const BOOLS:&[&str]=&["ad_active","ad_can_skip","ad_skip_pending","auto_seek_pending","command_pending","mute_known"];
        const TIMES:&[&str]=&["auto_mute_confirm_ms","ad_dispatch_ms","ad_mute_ms","ad_restore_ms","ad_skip_dispatch_ms","ad_skip_confirm_ms","seek_confirm_ms","command_confirm_ms","segment_fetch_ms"];
        const MUTE_REASONS:&[&str]=&["eligible","dispatched","confirmed","pre_muted","mode_off","passive","shared_controller","manual","suppressed","unknown_volume","stale_volume","roster_missing","screen_missing","controller_count","navigation_pending","command_pending","stale_playback","throttle","attempts_exhausted","skip_pending","transport_failed"];
        let mut current=serde_json::Map::new();
        for &k in BOOLS{current.insert(k.into(),json!(state[k].as_bool()));}
        current.insert("muted".into(),json!(if state["mute_known"]==true{state["muted"].as_bool()}else{None}));
        current.insert("playback".into(),json!(state["playback"].as_i64().filter(|n|(-2..=5).contains(n)||(1080..=1085).contains(n))));
        for &k in TIMES{current.insert(k.into(),json!(state[k].as_u64().filter(|n|*n<=3_600_000)));}
        for (k,allowed) in [("ad_mute_reason",MUTE_REASONS),("command_status",&["pending","delivered","failed","sent","unconfirmed"][..]),("segment_fetch_status",&["pending","ready","empty","failed","disabled"][..]),("reported_name_status",&["available","generic","absent","rejected","ambiguous","identity_mismatch","unobserved"][..]),("reported_name_source",&["lounge_receiver","lounge_device_info"][..]),("auto_mute_confirm_scope",&["advertisement","non_ad","prior_ad"][..])]{
            current.insert(k.into(),json!(state[k].as_str().filter(|v|allowed.contains(v))));
        }
        for k in ["ad_skips","ad_mutes"]{current.insert(k.into(),json!(state["segment_stats"][k].as_u64().filter(|n|*n<=1_000_000_000)));}
        let mut fields=vec![];
        for &k in BOOLS.iter().chain(TIMES).chain(["muted","playback","ad_mute_reason","command_status","segment_fetch_status","reported_name_status","reported_name_source","auto_mute_confirm_scope","ad_skips","ad_mutes"].iter()){
            let v=current.get(k).unwrap_or(&Value::Null);
            if self.last_telemetry.as_ref().is_none_or(|last|last.get(k)!=Some(v)){
                fields.push(Field{name:k,kind:kind(v),value:if v.is_null(){None}else{Some(v.clone())}});
            }
        }
        self.last_telemetry=Some(Value::Object(current));
        if !fields.is_empty(){self.push("player_state_changed".into(),fields,"internal",None,None,now);}
    }
    fn key_label(&self,k:&str)->String{
        if SHAPE_KEYS.contains(&k){return k.into()}
        let lower=k.to_ascii_lowercase();
        if ["id","token","secret","password","auth","address","cookie","url","account","key","uuid"].iter().any(|p|lower.contains(*p)){return "redacted".into()}
        if k.len()>64{return "other".into()}
        let result=(||{let pk=PKey::hmac(&self.key)?;let mut s=Signer::new(MessageDigest::sha256(),&pk)?;s.update(b"deviceInfo-field\0")?;s.update(k.as_bytes())?;s.sign_to_vec()})().ok();
        result.filter(|r|r.len()>=8).map(|r|format!("unknown:{}",r[..8].iter().map(|b|format!("{b:02x}")).collect::<String>())).unwrap_or_else(||"other".into())
    }
    fn inventory_walk(&self,v:&Value,path:&mut Vec<String>,rows:&mut Vec<Value>,truncated:&mut bool){
        if rows.len()>=24{*truncated=true;return}
        if !path.is_empty(){rows.push(json!({"path":path,"type":kind(v)}))}
        if path.last().is_some_and(|k|k=="redacted"){return}
        if path.len()>=3{if v.is_object()||v.is_array(){*truncated=true;}return}
        if let Some(o)=v.as_object(){
            for (k,value) in o{
                if rows.len()>=24{*truncated=true;break}
                let label=self.key_label(k);
                path.push(label);
                self.inventory_walk(value,path,rows,truncated);
                path.pop();
            }
        } else if let Some(a)=v.as_array(){
            if a.len()>4{*truncated=true;}
            for value in a.iter().take(4){if rows.len()>=24{*truncated=true;break}path.push("[]".into());self.inventory_walk(value,path,rows,truncated);path.pop();}
        }
    }
    fn metadata(&mut self,payload:&Value,screen:&str,now:Instant){
        if !self.valid(now)||self.count>=MAX_EVENTS||self.inventory_count>=4{return}
        // Inspect only the sole receiver in the authenticated sequenced roster.
        // Other controllers are never included. Retain only bounded key/type shapes.
        let result=(||->Option<Value>{
            let roster_obj;
            let roster=if let Some(raw)=payload["devices"].as_str(){if raw.len()>65536{return None}roster_obj=serde_json::from_str::<Unique>(raw).ok()?.0;roster_obj.as_array()?}else{payload["devices"].as_array()?};
            if roster.len()>128||roster.iter().any(|r|r["type"].as_str().is_none_or(str::is_empty)){return None}
            let mut screens=roster.iter().filter(|r|r["type"]=="LOUNGE_SCREEN");
            let row=screens.next()?;
            if screens.next().is_some()||screen.is_empty()||["screenId","screen_id"].iter().any(|k|row.get(*k).is_some_and(|v|v.as_str()!=Some(screen))){return None}
            let Some(value)=row.get("deviceInfo").filter(|v|!v.is_null()) else{return Some(json!({"status":"absent","representation":"absent","fields":[],"truncated":false}))};
            let parsed;
            let (info,representation)=if let Some(raw)=value.as_str(){if raw.len()>8192{return None}parsed=serde_json::from_str::<Unique>(raw).ok()?.0;(&parsed,"string")}else{(value,"object")};
            if !info.is_object()||info.as_object().is_none_or(|o|o.len()>64)||serde_json::to_writer(Budget(8192),info).is_err()||["screenId","screen_id"].iter().any(|k|info.get(*k).is_some_and(|v|v.as_str()!=Some(screen))){return None}
            let mut rows=vec![];let mut truncated=false;
            self.inventory_walk(info,&mut vec![],&mut rows,&mut truncated);
            Some(json!({"status":"available","representation":representation,"fields":rows,"truncated":truncated}))
        })().unwrap_or_else(||json!({"status":"rejected","representation":"unknown","fields":[],"truncated":false}));
        if self.last_inventory.as_ref()==Some(&result){return}
        self.inventory_count+=1;self.last_inventory=Some(result.clone());
        self.push("device_info_observed".into(),vec![],"receiver",None,Some(result),now);
    }
    pub fn snapshot(&mut self,now:Instant)->Value{
        let active=self.valid(now)&&self.count<MAX_EVENTS;
        let encode=|e:&Entry|json!({"ordinal":e.ordinal,"event":e.event,"elapsed_ms":e.elapsed_ms,"source":e.source,"stream_confirmed":e.confirmed,"inventory":e.inventory,"fields":e.fields.iter().map(|f|{let mut out=json!({"name":f.name,"type":f.kind});if let Some(v)=&f.value{out["value"]=v.clone();}out}).collect::<Vec<_>>() });
        let mut result=json!({"active":active,"records":self.ring.iter().map(&encode).collect::<Vec<_>>()});
        if !self.manual_ring.is_empty(){result["manual_records"]=Value::Array(self.manual_ring.iter().map(&encode).collect());}
        result
    }
}
#[cfg(test)] mod tests {
    use super::*;
    #[test] fn off_expired_and_reset(){let t=Instant::now();let mut d=Diagnostic::default();d.observe("adPlaying",&json!({"state":13}),t);assert_eq!(d.snapshot(t),json!({"active":false,"records":[]}));d.start(t).unwrap();d.observe("adPlaying",&json!({"state":13}),t);assert_eq!(d.snapshot(t)["records"].as_array().unwrap().len(),1);assert_eq!(d.snapshot(t+WINDOW),json!({"active":false,"records":[]}));d.start(t+WINDOW).unwrap();d.stop();assert_eq!(d.snapshot(t+WINDOW)["records"],json!([]));}
    #[test] fn safe_types_and_normalized_values_never_private_data(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();let p=json!({"state":424242,"isSkipEnabled":true,"adState":null,"overlay":{"secretNestedName":"PRIVATE-QUESTION"},"surveyState":["PRIVATE-ANSWER"],"overlayType":"PRIVATE-VALUE","videoId":"PRIVATE-ID","question":"PRIVATE-QUESTION","PRIVATE-KEY":"PRIVATE-ACCOUNT"});d.observe("onAdStateChange",&p,t);let v=d.snapshot(t);assert_eq!(v["records"][0]["event"],"onAdStateChange");assert_eq!(v["records"][0]["fields"],json!([{"name":"state","type":"number"},{"name":"adState","type":"null"},{"name":"isSkipEnabled","type":"bool","value":true},{"name":"surveyState","type":"array"},{"name":"overlayType","type":"string"},{"name":"overlay","type":"object"}]));let txt=v.to_string();for secret in ["424242","PRIVATE-","secretNestedName","videoId","question"]{assert!(!txt.contains(secret),"leaked {secret}");}}
    #[test] fn value_scope_and_elapsed_are_bounded(){
        let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();
        d.observe("adPlaying",&json!({"adState":"1081","isSkipEnabled":"true","currentTime":"12.3456","adDuration":"9999999","state":"PRIVATE","videoId":"PRIVATE"}),t+Duration::from_millis(420));
        d.observe("onVolumeChanged",&json!({"muted":"0","volume":"35","state":"1"}),t+Duration::from_millis(500));
        d.observe("onVoteStateChange",&json!({"state":"1","isSkipEnabled":"true","overlay":{"private":"SECRET"}}),t+Duration::from_millis(600));
        d.observe("unknownSurveyThing",&json!({"state":"1","muted":true,"volume":100}),t+Duration::from_millis(700));
        let v=d.snapshot(t+Duration::from_millis(800));let r=v["records"].as_array().unwrap();
        assert_eq!(r[0]["elapsed_ms"],420);assert_eq!(r[1]["elapsed_ms"],500);
        let values=|r:&Value|r["fields"].as_array().unwrap().iter().filter(|f|f.get("value").is_some()).cloned().collect::<Vec<_>>();
        assert_eq!(values(&r[0]),vec![json!({"name":"adState","type":"string","value":1081}),json!({"name":"isSkipEnabled","type":"string","value":true}),json!({"name":"currentTime","type":"string","value":12.346})]);
        assert_eq!(values(&r[1]),vec![json!({"name":"muted","type":"string","value":false}),json!({"name":"volume","type":"string","value":35})]);
        assert!(values(&r[2]).is_empty()&&values(&r[3]).is_empty());
        assert!(!v.to_string().contains("PRIVATE")&&!v.to_string().contains("SECRET"));
        for invalid in [json!({"x":1}),json!([1]),json!("true-private"),json!(-1),json!("1e0")]{assert!(safe_value("onVolumeChanged","muted",&invalid).is_none());}
    }
    #[test] fn unknown_names_keyed_and_bounded(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();d.observe("unknownSurveyThing",&Value::Null,t);d.observe("unknownSurveyThing",&Value::Null,t);d.observe("someone@example.com",&Value::Null,t);d.observe(&"a".repeat(65),&Value::Null,t);let v=d.snapshot(t);let r=v["records"].as_array().unwrap();let digest=r[0]["event"].as_str().unwrap().to_owned();assert!(digest.starts_with("unknown:")&&digest.len()==24);assert_eq!(r[1]["event"],digest);assert_eq!(r[2]["event"],"other");assert_eq!(r[3]["event"],"other");assert!(!v.to_string().contains("unknownSurveyThing"));d.start(t).unwrap();d.observe("unknownSurveyThing",&Value::Null,t);assert_ne!(d.snapshot(t)["records"][0]["event"],digest);}
    #[test] fn ring_and_capture_caps(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();for _ in 0..300{d.observe("nowPlaying",&json!({"state":1}),t);}let v=d.snapshot(t);let r=v["records"].as_array().unwrap();assert_eq!(v["active"],false);assert_eq!(r.len(),32);assert_eq!(r[0]["ordinal"],225);assert_eq!(r[31]["ordinal"],256);}
    #[test] fn audio_guard_capture_dedup_and_bound(){
        let t=Instant::now();let mut d=Diagnostic::default();
        d.audio_guard("ready",0,true,Some(1),None,None,t);
        assert_eq!(d.snapshot(t)["records"],json!([]));
        d.start(t).unwrap();
        d.audio_guard("control_in_flight",0,false,Some(10),Some(100),Some(50),t);
        d.audio_guard("control_in_flight",0,false,Some(20),Some(110),Some(60),t+Duration::from_millis(10));
        d.audio_guard("dispatch_restore",1,false,Some(30),Some(120),Some(70),t+Duration::from_millis(20));
        d.audio_guard("awaiting_fresh_volume",1,false,Some(40),Some(61_000),None,t+Duration::from_millis(30));
        d.audio_guard("PRIVATE",1,false,None,None,None,t+Duration::from_millis(40));
        let snap=d.snapshot(t+Duration::from_millis(50));let rows=snap["records"].as_array().unwrap();
        assert_eq!(rows.len(),3);
        assert_eq!(rows[0]["event"],"audio_restore_guard");
        assert_eq!(rows[1]["elapsed_ms"],20);
        assert!(!snap.to_string().contains("PRIVATE")&&!snap.to_string().contains("61000"));
        d.stop();assert_eq!(d.snapshot(t+Duration::from_millis(60))["records"],json!([]));
    }
    #[test] fn backwards_time_clears(){let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();d.observe("adPlaying",&Value::Null,t+Duration::from_secs(2));assert_eq!(d.snapshot(t+Duration::from_secs(1)),json!({"active":false,"records":[]}));}
}

mod runtime {
    use super::*;
    use std::sync::{Arc,Mutex,Weak};
    #[derive(Default)]
    pub struct Capture { generation:u64,current:Option<u64>,live:bool,ring:Diagnostic }
    pub type Handle=Arc<Mutex<Capture>>;
    #[derive(Clone,Copy,Debug,Eq,PartialEq)]
    pub enum CaptureError{Busy,Internal}
    impl Capture {
        pub fn invalidate(&mut self){self.current=None;self.live=false;self.ring.last_telemetry=None;}
        pub fn start(&mut self)->Result<Value,CaptureError>{
            let now=Instant::now();if self.ring.valid(now){return Err(CaptureError::Busy)}
            self.ring.start(now).map_err(|_|CaptureError::Internal)?;
            Ok(json!({"started":true,"window_seconds":60,"max_events":256,"retained_events":32}))
        }
        pub fn active(&mut self)->bool{self.ring.valid(Instant::now())}
        pub fn phase(&mut self,event:&str,reason:Option<&str>,count:Option<u32>,wait:Option<u64>){self.ring.phase(event,reason,count,wait,Instant::now());}
        pub fn metadata(&mut self,payload:&Value,screen:&str){self.ring.metadata(payload,screen,Instant::now());}
        pub fn telemetry(&mut self,state:&Value){self.ring.telemetry(state,Instant::now());}
        pub fn command(&mut self,event:&str,group:&str,action:Option<&str>,muted:Option<bool>,ok:Option<bool>){self.ring.command(event,group,action,muted,ok,Instant::now());}
        pub fn audio_guard(&mut self,reason:&'static str,attempt:u8,fresh:bool,playback_age:Option<u64>,volume_age:Option<u64>,main_age:Option<u64>){self.ring.audio_guard(reason,attempt,fresh,playback_age,volume_age,main_age,Instant::now());}
        pub fn manual_control(&mut self,action:&str,phase:&str,reason:Option<&str>,duration:Option<u64>){self.ring.manual_control(action,phase,reason,duration,Instant::now());}
        pub fn read(&mut self)->Value{self.ring.snapshot(Instant::now())}
        pub fn stop(&mut self)->Value{self.ring.stop();json!({"stopped":true})}
    }
    pub struct ReaderEpoch{handle:Handle,generation:u64}
    impl ReaderEpoch {
        pub fn begin(handle:Handle)->Option<Self>{let generation={let mut c=handle.lock().ok()?;c.invalidate();let next=c.generation.checked_add(1)?;c.generation=next;c.current=Some(next);c.phase("reader_opened",None,None,None);next};Some(Self{handle,generation})}
        pub fn confirm(&self){if let Ok(mut c)=self.handle.lock(){if c.current==Some(self.generation)&&!c.live{c.live=true;c.phase("reader_confirmed",None,None,None);}}}
        pub fn observe(&self,name:&str,payload:&Value){
            if matches!(name,"c"|"S"|"loungeStatus"|"loungeScreenDisconnected"|"stop"){return;}
            if let Ok(mut c)=self.handle.lock(){if c.current==Some(self.generation){let confirmed=c.live;c.ring.observe_receiver(name,payload,Some(confirmed),Instant::now());}}
        }
    }
    impl Drop for ReaderEpoch{fn drop(&mut self){if let Ok(mut c)=self.handle.lock(){if c.current==Some(self.generation){c.phase("reader_closed",None,None,None);c.invalidate();}}}}
    pub fn janitor(mut handles:Vec<Weak<Mutex<Capture>>>)->std::io::Result<()> {
        if handles.is_empty(){return Ok(())}
        std::thread::Builder::new().name("debug-event-expiry".into()).spawn(move||{while !handles.is_empty(){handles.retain(|h|if let Some(v)=h.upgrade(){if let Ok(mut c)=v.lock(){let _=c.ring.valid(Instant::now());}true}else{false});std::thread::sleep(Duration::from_millis(250));}})?;Ok(())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test] fn runtime_offline_capture_survives_epochs_and_ignores_stale_readers(){
            let a=Handle::default();let b=Handle::default();
            a.lock().unwrap().start().unwrap();
            assert_eq!(a.lock().unwrap().start(),Err(CaptureError::Busy));
            a.lock().unwrap().phase("attempt_started",None,None,None);
            let one=ReaderEpoch::begin(a.clone()).unwrap();
            one.observe("onOverlayStateChange",&json!({"state":"secret","sensitive":"secret"}));
            one.confirm();one.confirm();
            let prior=a.lock().unwrap().read();
            assert_eq!(prior["records"][2]["stream_confirmed"],false);
            assert_eq!(prior["records"].as_array().unwrap().len(),4);
            assert_eq!(b.lock().unwrap().read()["records"],json!([]));
            let two=ReaderEpoch::begin(a.clone()).unwrap();one.confirm();one.observe("nowPlaying",&json!({"state":1}));drop(one);
            two.confirm();two.observe("nowPlaying",&json!({"state":1}));drop(two);
            let v=a.lock().unwrap().read();let r=v["records"].as_array().unwrap();
            assert_eq!(r.len(),8);assert_eq!(r[6]["stream_confirmed"],true);assert_eq!(r[7]["event"],"reader_closed");
            assert!(a.lock().unwrap().active());a.lock().unwrap().stop();
            assert_eq!(a.lock().unwrap().read()["records"],json!([]));
        }
        #[test] fn metadata_is_bounded_shape_only(){
            let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();
            let p=json!({"devices":[{"type":"LOUNGE_SCREEN","screenId":"SECRET-SCREEN","deviceInfo":{"brand":"PRIVATE-BRAND","model":"PRIVATE-MODEL","nestedSecret":"PRIVATE-RAW","randomField":{"capabilities":[true,"PRIVATE-URL"]},"token":"PRIVATE-TOKEN"}},{"type":"REMOTE_CONTROL","deviceInfo":{"brand":"CONTROLLER-ONLY"}}]});
            d.metadata(&p,"SECRET-SCREEN",t);
            d.metadata(&p,"SECRET-SCREEN",t);
            let s=d.snapshot(t);assert_eq!(s["records"].as_array().unwrap().len(),1);
            let shape=&s["records"][0]["inventory"];assert_eq!(shape["status"],"available");
            let txt=s.to_string();for secret in ["PRIVATE-","SECRET-SCREEN","CONTROLLER-ONLY","randomField","nestedSecret"]{assert!(!txt.contains(secret),"{secret}")}
            assert!(txt.contains("unknown:")&&txt.contains("redacted")&&txt.contains("brand")&&txt.contains("model"));
            d.metadata(&p,"wrong",t);assert_eq!(d.snapshot(t)["records"][1]["inventory"]["status"],"rejected");
            let encoded=json!({"devices":[{"type":"LOUNGE_SCREEN","deviceInfo":r#"{"brand":"one","brand":"two"}"#}]});
            let mut d=Diagnostic::default();d.start(t).unwrap();d.metadata(&encoded,"screen",t);
            assert_eq!(d.snapshot(t)["records"][0]["inventory"]["status"],"rejected");
        }
        #[test] fn telemetry_delta_and_command_scope(){
            let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();
            let state=json!({"ad_active":true,"mute_known":false,"muted":true,"ad_mute_reason":"PRIVATE","segment_stats":{"ad_mutes":1},"video_id":"PRIVATE-ID"});
            d.telemetry(&state,t);d.telemetry(&state,t);
            d.command("command_queued","auto_volume",Some("setVolume"),Some(true),None,t);
            d.command("command_transport_result","auto_volume",None,None,Some(true),t);
            d.command("command_queued","manual",Some("PRIVATE-RAW"),None,None,t);
            let snap=d.snapshot(t);let records=snap["records"].as_array().unwrap();
            assert_eq!(records.len(),4);assert!(!snap.to_string().contains("PRIVATE"));
            let muted=records[0]["fields"].as_array().unwrap().iter().find(|f|f["name"]=="muted").unwrap();
            assert_eq!(muted["type"],"null");assert!(muted.get("value").is_none());
            assert_eq!(records[1]["fields"][2]["value"],true);
            // Worst-case 32 full-state rows remain well within IPC cap.
            for i in 0..32{d.telemetry(&json!({"ad_active":i%2==0,"ad_mute_ms":i,"segment_stats":{"ad_mutes":i}}),t)}
            assert!(serde_json::to_vec(&d.snapshot(t)).unwrap().len()<262_144);
        }
        #[test] fn manual_control_is_opt_in_bounded_and_allowlisted(){
            let t=Instant::now();let mut d=Diagnostic::default();
            d.manual_control("mute","requested",None,None,t);assert_eq!(d.snapshot(t)["records"],json!([]));
            d.start(t).unwrap();
            d.manual_control("PRIVATE-MEDIA","requested",None,None,t);
            d.manual_control("mute","PRIVATE-PHASE",None,None,t);
            d.manual_control("mute","accepted",Some("PRIVATE-TICKET"),Some(60_001),t);
            d.manual_control("mute","receiver_confirmed",None,Some(435),t+Duration::from_millis(435));
            d.manual_control("seek","confirmation_timeout",Some("confirmation_timeout"),Some(7001),t+Duration::from_secs(8));
            let snap=d.snapshot(t+Duration::from_secs(8));let rows=snap["records"].as_array().unwrap();assert_eq!(rows.len(),3);
            assert_eq!(rows[0]["fields"].as_array().unwrap().len(),2);assert_eq!(rows[1]["fields"][2]["value"],435);
            assert_eq!(rows[2]["fields"][1]["value"],"confirmation_timeout");assert!(!snap.to_string().contains("PRIVATE"));
            d.stop();d.manual_control("mute","requested",None,None,t+Duration::from_secs(9));assert_eq!(d.snapshot(t+Duration::from_secs(9))["records"],json!([]));
        }
        #[test] fn manual_retention_survives_receiver_flood_without_extra_ordinals(){
            let t=Instant::now();let mut d=Diagnostic::default();d.start(t).unwrap();
            let phases=["requested","accepted","dispatch_ready","receiver_confirmed"];
            for action in ["pause","play"]{
                for phase in phases{d.manual_control(action,phase,Some("PRIVATE-TICKET"),Some(1373),t);}
                for i in 0..40{d.observe("nowPlaying",&json!({"state":1,"currentTime":i,"videoId":"PRIVATE-MEDIA"}),t);}
            }
            let snap=d.snapshot(t);let all=snap["records"].as_array().unwrap();let manual=snap["manual_records"].as_array().unwrap();
            assert_eq!(all.len(),32);assert!(all.iter().all(|r|r["event"]!="manual_control"));assert_eq!(manual.len(),8);assert_eq!(d.count,88);
            for (i,row) in manual.iter().enumerate(){assert_eq!(row["fields"][0]["value"],if i<4{"pause"}else{"play"});assert_eq!(row["fields"][1]["value"],phases[i%4]);assert_eq!(row["ordinal"].as_u64(),Some((if i<4{i+1}else{i+41}) as u64));}
            assert!(!snap.to_string().contains("PRIVATE"));assert!(serde_json::to_vec(&snap).unwrap().len()<262_144);
            d.stop();assert_eq!(d.snapshot(t),json!({"active":false,"records":[]}));assert_eq!(d.manual_ring.capacity(),0);
            d.start(t).unwrap();for _ in 0..MAX_EVENTS {d.manual_control("pause","requested",None,None,t);}
            d.manual_control("play","requested",None,None,t);let capped=d.snapshot(t);let manual=capped["manual_records"].as_array().unwrap();
            assert_eq!(d.count,MAX_EVENTS);assert_eq!(manual.len(),MANUAL_LIMIT);assert_eq!(manual[0]["ordinal"],225);assert_eq!(manual[31]["ordinal"],256);
            assert_eq!(capped["active"],false);assert_eq!(d.snapshot(t+WINDOW),json!({"active":false,"records":[]}));assert_eq!(d.manual_ring.capacity(),0);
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
