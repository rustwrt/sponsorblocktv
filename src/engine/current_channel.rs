// SPDX-License-Identifier: GPL-3.0-or-later
//! One explicitly requested, read-only channel lookup is bound to a confirmed
//! receiver video generation. No network, persistence or per-poll lookup.
use serde_json::{json,Value};

const GEN:&str="_current_channel_generation";
const CONFIRMED:&str="_current_channel_confirmed";

pub(super) fn invalidate(s:&mut Value){
    // Never reuse a generation within an engine epoch. u64 exhaustion fails
    // closed (zero is reserved for unavailable).
    let next=match s.get(GEN){
        None=>1,
        Some(v)=>v.as_u64().filter(|n|*n!=0).and_then(|n|n.checked_add(1)).unwrap_or(0),
    };
    s[GEN]=json!(next);
    s[CONFIRMED]=json!(false);
}
pub(super) fn confirm(s:&mut Value){ s[CONFIRMED]=json!(true); }
fn video_id(s:&Value)->Option<&str>{
    s["video_id"].as_str().filter(|v|v.len()==11&&v.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b)))
}
pub(super) fn ready(s:&Value)->bool{
    s[CONFIRMED]==true&&s["connection"]=="connected"&&s["position_known"]==true&&s["ad_active"]==false&&
    matches!(s["playback"].as_i64(),Some(1|2))&&s["command_pending"]==false&&
    s[GEN].as_u64().is_some_and(|n|n>0)&&video_id(s).is_some()
}
pub(super) fn source(s:&Value,epoch:&str)->Option<Value>{
    if !ready(s)||epoch.len()!=32||!epoch.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)){return None;}
    Some(json!({"video_id":video_id(s)?,"context":format!("{}:{}",epoch,s[GEN].as_u64()?)}))
}
pub(super) fn sanitize_snapshot(s:&mut Value){
    let available=ready(s);
    if let Some(o)=s.as_object_mut(){o.remove(GEN);o.remove(CONFIRMED);o.insert("current_channel_ready".into(),json!(available));}
}
#[cfg(test)] mod tests{
    use super::*;
    const E:&str="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fn state()->Value{let mut s=json!({"connection":"connected","position_known":true,"ad_active":false,"playback":1,"video_id":"abcdefghijk","command_pending":false});invalidate(&mut s);confirm(&mut s);s}
    #[test] fn ready_and_private_snapshot(){let s=state();assert_eq!(source(&s,E).unwrap()["context"],format!("{E}:1"));let mut p=s.clone();sanitize_snapshot(&mut p);assert_eq!(p["current_channel_ready"],true);assert!(p.get(GEN).is_none()&&p.get(CONFIRMED).is_none());}
    #[test] fn rejects_unconfirmed_ad_offline_busy(){for(k,v) in [("position_known",json!(false)),("connection",json!("disconnected")),("ad_active",json!(true)),("playback",json!(3)),("video_id",json!("../bad")),("command_pending",json!(true))]{let mut s=state();s[k]=v;assert!(source(&s,E).is_none(),"{k}");}}
    #[test] fn same_video_different_epoch_or_generation(){let mut s=state();let old=source(&s,E).unwrap();invalidate(&mut s);assert!(source(&s,E).is_none());confirm(&mut s);assert_ne!(old,source(&s,E).unwrap());assert_ne!(source(&s,E),source(&s,"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));s[GEN]=json!(u64::MAX);invalidate(&mut s);assert!(source(&s,E).is_none());invalidate(&mut s);assert!(source(&s,E).is_none());}
}
