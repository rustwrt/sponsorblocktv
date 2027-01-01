use serde_json::{json,Value};
use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
pub(super) const PRIVATE:&str="_dry_run_session";
pub(super) const WRITE_BUSY:&str="_dry_run_write_busy";
const MAX:usize=32;
#[derive(Default)] pub(super) struct Writes(Arc<AtomicUsize>);
pub(super) struct WriteTicket(Arc<AtomicUsize>);
impl Drop for WriteTicket{fn drop(&mut self){self.0.fetch_sub(1,Ordering::Release);}}
impl Writes{
 pub(super) fn reserve(&self,s:&mut Value)->WriteTicket{debug_assert!(!active(s));self.0.fetch_add(1,Ordering::AcqRel);s[WRITE_BUSY]=json!(true);WriteTicket(self.0.clone())}
 pub(super) fn publish(&self,s:&mut Value){let busy=self.0.load(Ordering::Acquire)!=0;if s[WRITE_BUSY].as_bool()!=Some(busy){s[WRITE_BUSY]=json!(busy);}}
}
pub(super) fn active(s:&Value)->bool{s["dry_run_active"]==true}
pub(super) fn status(s:&Value)->Value{json!({"schema":1,"active":active(s),"events":s[PRIVATE]["events"].as_array().cloned().unwrap_or_default()})}
#[derive(Debug,PartialEq,Eq)]pub(super) enum StartError{Offline,Busy}
pub(super) fn start(s:&mut Value)->Result<Value,StartError>{
 if active(s){return Ok(status(s));}
 if s["connection"]!="connected"{return Err(StartError::Offline);}
 if s["mute_known"]!=true||s["muted"]!=false||!s["volume"].as_f64().is_some_and(|x|x.fract()==0.&&(0.0..=100.0).contains(&x))||
    s["_settings_audio_busy"].as_bool()!=Some(false)||s["_runtime_segment_seek_busy"].as_bool()!=Some(false)||s[WRITE_BUSY].as_bool()!=Some(false)||
    ["command_pending","ad_active","ad_skip_pending","auto_seek_pending"].iter().any(|k|s[*k]!=false){return Err(StartError::Busy);}
 s["dry_run_active"]=json!(true);s[PRIVATE]=json!({"started_ms":super::segment_undo::now_ms(),"last_ms":null,"last_action":null,"seq":0,"events":[]});Ok(status(s))
}
pub(super) fn stop(s:&mut Value)->Value{s["dry_run_active"]=json!(false);status(s)}
// True means suppress. Record only sanitized decision categories, no payload,
// tokens, volume, video, target/seek positions, or fabricated confirmations.
pub(super) fn would_send(s:&mut Value,action:&str)->bool{
 if !active(s){return false;}
 if !matches!(action,"skip_ad"|"mute"|"restore_audio"|"skip_segment"|"autoplay"|"manual_blocked"){return true;}
 let now=super::segment_undo::now_ms();let Some(session)=s.get_mut(PRIVATE).and_then(Value::as_object_mut)else{return true};
 let prev=session.get("last_ms").and_then(Value::as_u64);
 if session.get("last_action").and_then(Value::as_str)==Some(action)&&prev.is_some_and(|t|now.saturating_sub(t)<5_000){return true;}
 let seq=session.get("seq").and_then(Value::as_u64).unwrap_or(0).saturating_add(1);
 let elapsed=now.saturating_sub(session.get("started_ms").and_then(Value::as_u64).unwrap_or(now));
 if let Some(events)=session.get_mut("events").and_then(Value::as_array_mut){if events.len()==MAX{events.remove(0);}events.push(json!({"seq":seq,"elapsed_ms":elapsed,"action":action,"phase":if action=="manual_blocked"{"blocked"}else{"would_send"}}));}
 session.insert("seq".into(),json!(seq));session.insert("last_ms".into(),json!(now));session.insert("last_action".into(),json!(action));true
}
#[cfg(test)]mod tests{use super::*;
 fn clean()->Value{json!({"connection":"connected","mute_known":true,"muted":false,"volume":42,"_settings_audio_busy":false,"_runtime_segment_seek_busy":false,"_dry_run_write_busy":false,"command_pending":false,"ad_active":false,"ad_skip_pending":false,"auto_seek_pending":false,"lifetime_stats":{"ad_mutes":9}})}
 #[test]fn exact_admission_and_bounded_log(){let mut s=clean();let w=Writes::default();let a=w.reserve(&mut s);let b=w.reserve(&mut s);assert_eq!(start(&mut s),Err(StartError::Busy));drop(a);w.publish(&mut s);assert_eq!(start(&mut s),Err(StartError::Busy));drop(b);w.publish(&mut s);assert!(start(&mut s).is_ok());for _ in 0..100{assert!(would_send(&mut s,"skip_ad"));assert!(would_send(&mut s,"mute"));}let x=status(&s);assert_eq!(x["events"].as_array().unwrap().len(),32);assert_eq!(s["lifetime_stats"]["ad_mutes"],9);assert_eq!(s["muted"],false);assert_eq!(stop(&mut s)["active"],false);assert!(!would_send(&mut s,"mute"));}
 #[test]fn refusing_owned_pending_unknown(){for k in ["_settings_audio_busy","_runtime_segment_seek_busy",WRITE_BUSY,"command_pending","ad_active","ad_skip_pending","auto_seek_pending","muted"]{let mut s=clean();s[k]=json!(true);let old=s.clone();assert_eq!(start(&mut s),Err(StartError::Busy));assert_eq!(s,old);}let mut s=clean();s["mute_known"]=json!(false);assert_eq!(start(&mut s),Err(StartError::Busy));s["connection"]=json!("disconnected");assert_eq!(start(&mut s),Err(StartError::Offline));}
}
