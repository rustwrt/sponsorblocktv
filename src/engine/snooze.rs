// SPDX-License-Identifier: GPL-3.0-or-later
//! Ephemeral, per-device automation pause. No wall clock, flash writes, or
//! network probes. Existing owned-audio recovery is deliberately independent.
use serde_json::{json, Value};
use std::{sync::OnceLock,time::Instant};
const KEY:&str="_automation_snooze";
const MODES:&[&str]=&["off","15m","1h"];
static ORIGIN:OnceLock<Instant>=OnceLock::new();
fn now_ms()->u64 {ORIGIN.get_or_init(Instant::now).elapsed().as_millis().min(u64::MAX as u128) as u64}
#[derive(Debug,PartialEq,Eq)]
pub enum Error { InvalidMode }
fn set_at(s:&mut Value,mode:&str,now:u64)->Result<Value,Error>{
    if !MODES.contains(&mode){return Err(Error::InvalidMode)}
    let next=match mode{
        "off"=>Value::Null,
        "15m"=>json!({"mode":mode,"until_ms":now.saturating_add(900_000)}),
        "1h"=>json!({"mode":mode,"until_ms":now.saturating_add(3_600_000)}),
        _=>return Err(Error::InvalidMode),
    };
    if next.is_null(){if let Some(m)=s.as_object_mut(){m.remove(KEY);}}else{s[KEY]=next;}
    Ok(status_at(s,now))
}
pub fn set(s:&mut Value,mode:&str)->Result<Value,Error>{set_at(s,mode,now_ms())}
fn current(s:&Value,now:u64)->Option<(&'static str,Option<u64>)>{
    let st=&s[KEY];
    match st["mode"].as_str(){
        Some("15m"|"1h")=>{
            let mode=if st["mode"]=="15m"{"15m"}else{"1h"};
            let until=st["until_ms"].as_u64().filter(|t|*t>now)?;
            let left=until-now;let limit=if mode=="15m"{900_000}else{3_600_000};
            (left<=limit).then_some((mode,Some(left)))
        }
        _=>None,
    }
}
fn status_at(s:&Value,now:u64)->Value{
    match current(s,now){Some((mode,remaining))=>json!({"mode":mode,"active":true,"remaining_ms":remaining}),None=>json!({"mode":"off","active":false,"remaining_ms":Value::Null})}
}
pub fn status(s:&Value)->Value{status_at(s,now_ms())}
/// Legacy v0 clones state; remove the internal target and monotonic deadline.
pub fn sanitize_snapshot(s:&mut Value){let public=status(s);if let Some(m)=s.as_object_mut(){m.remove(KEY);m.insert("snooze".into(),public);}}
fn active_at(s:&mut Value,now:u64)->bool{
    if s.get(KEY).is_none(){return false}
    let active=current(s,now).is_some();
    if !active{if let Some(m)=s.as_object_mut(){m.remove(KEY);}}
    active
}
pub fn active(s:&mut Value)->bool{active_at(s,now_ms())}
#[cfg(test)]
mod tests{
 use super::*;
 fn tv()->Value{json!({"connection":"connected","ad_active":false,"position_known":true,"playback":1,"video_id":"abcdefghijk"})}
 #[test]fn monotonic_deadline_and_replacement(){let mut s=tv();assert_eq!(set_at(&mut s,"15m",100).unwrap()["remaining_ms"],900_000);assert!(active_at(&mut s,900_099));assert!(!active_at(&mut s,900_100));assert!(s.get(KEY).is_none());set_at(&mut s,"1h",1000).unwrap();assert_eq!(status_at(&s,2000)["remaining_ms"],3_599_000);set_at(&mut s,"off",2001).unwrap();assert!(!active_at(&mut s,2001));}
 #[test]fn timed_snooze_survives_confirmed_video_changes_and_expires_at_deadline(){
     for (mode,limit) in [("15m",900_000u64),("1h",3_600_000)]{
         let mut s=tv();set_at(&mut s,mode,100).unwrap();
         s["video_id"]=json!("other123456");
         assert!(active_at(&mut s,200));assert_eq!(status_at(&s,200)["mode"],mode);
         assert_eq!(status_at(&s,200)["remaining_ms"],limit-100);
         s["video_id"]=json!("abcdefghijk");
         assert!(active_at(&mut s,100+limit-1));assert!(!active_at(&mut s,100+limit));
         assert_eq!(status_at(&s,100+limit)["mode"],"off");assert!(s.get(KEY).is_none());
     }
 }
 #[test]fn removed_video_and_unknown_mode_fail_without_mutation(){let mut s=tv();set_at(&mut s,"1h",0).unwrap();let before=s.clone();assert_eq!(set_at(&mut s,"anything",1),Err(Error::InvalidMode));assert_eq!(s,before);assert_eq!(set_at(&mut s,"video",1),Err(Error::InvalidMode));assert_eq!(s,before);}
 #[test]fn scope_and_public_privacy(){let mut a=tv();let b=tv();set_at(&mut a,"15m",0).unwrap();assert!(status_at(&a,1)["active"]==true);assert!(!status_at(&b,1).to_string().contains("abcdefghijk"));assert!(!status_at(&a,1).to_string().contains("abcdefghijk"));assert_eq!(status_at(&b,1)["mode"],"off");let mut snap=a.clone();sanitize_snapshot(&mut snap);assert!(snap.get(KEY).is_none());assert!(!snap["snooze"].to_string().contains("abcdefghijk"));}
 #[test]fn legacy_video_record_is_inert_and_removed(){let mut s=tv();s[KEY]=json!({"mode":"video","video_id":"abcdefghijk"});assert_eq!(status_at(&s,0)["mode"],"off");assert!(!active_at(&mut s,0));assert!(s.get(KEY).is_none());}
 #[test]fn invalid_runtime_record_fails_out(){let mut s=tv();s[KEY]=json!({"mode":"1h","until_ms":u64::MAX});assert!(!active_at(&mut s,0));assert!(s.get(KEY).is_none());}
}
