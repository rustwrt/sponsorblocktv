// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{json,Value};
use std::{collections::VecDeque,time::{Instant,SystemTime,UNIX_EPOCH}};
const AC:usize=16; const CC:usize=12;
fn now()->Option<u64>{SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d|d.as_secs()).filter(|n|(1577836800..=4102444800).contains(n))}
#[derive(Clone,Copy,PartialEq,Eq,Debug)] enum Action{SkipAd,SkipSegment,Mute,Restore,Autoplay}
impl Action{fn wire(cmd:&str,muted:Option<bool>)->Option<Self>{match (cmd,muted){("skipAd",_)=>Some(Self::SkipAd),("seekTo",_)=>Some(Self::SkipSegment),("setVolume",Some(true))=>Some(Self::Mute),("setVolume",Some(false))=>Some(Self::Restore),("setAutoplayMode",_)=>Some(Self::Autoplay),_=>None}}fn label(self)->&'static str{match self{Self::SkipAd=>"skip_ad",Self::SkipSegment=>"skip_segment",Self::Mute=>"mute",Self::Restore=>"restore_audio",Self::Autoplay=>"autoplay"}}fn volume(self)->bool{matches!(self,Self::Mute|Self::Restore)}}
// Admission-only reason, independent of any transport outcome.
#[derive(Clone,Copy,PartialEq,Eq,Debug)] pub(super) enum Reason{AdSkippable,Advertisement,AggressiveNonMain,MainContent,EarlyContent,AutoMuteDisabled,SegmentMatch,AutoplayMismatch}
impl Reason{
 fn action(self)->Action{match self{Self::AdSkippable=>Action::SkipAd,Self::Advertisement|Self::AggressiveNonMain=>Action::Mute,Self::MainContent|Self::EarlyContent|Self::AutoMuteDisabled=>Action::Restore,Self::SegmentMatch=>Action::SkipSegment,Self::AutoplayMismatch=>Action::Autoplay}}
 fn label(self)->&'static str{match self{Self::AdSkippable=>"ad_skippable",Self::Advertisement=>"advertisement",Self::AggressiveNonMain=>"aggressive_non_main",Self::MainContent=>"main_content",Self::EarlyContent=>"early_content",Self::AutoMuteDisabled=>"auto_mute_disabled",Self::SegmentMatch=>"segment_match",Self::AutoplayMismatch=>"autoplay_mismatch"}}
}
const MAX_DISCONNECT_MS:u128=30*24*60*60*1000;
#[derive(Clone,Copy,PartialEq,Eq,Debug)] enum Phase{Queued,Accepted,Failed,Unknown}
impl Phase{fn label(self)->&'static str{match self{Self::Queued=>"queued",Self::Accepted=>"transport_accepted",Self::Failed=>"transport_failed",Self::Unknown=>"outcome_unknown"}}}
#[derive(Clone,Copy,PartialEq,Eq,Debug)] enum Link{Connected,Offline,Network,Auth,Unknown}
impl Link{fn from(connected:bool,reason:&str)->Self{if connected{Self::Connected}else{match reason{"offline"=>Self::Offline,"network_error"=>Self::Network,"auth_error"=>Self::Auth,_=>Self::Unknown}}}fn label(self)->&'static str{match self{Self::Connected=>"connected",Self::Offline=>"offline",Self::Network=>"network_error",Self::Auth=>"auth_error",Self::Unknown=>"unknown"}}}
#[derive(Debug)] struct Activity{seq:u64,at:Option<u64>,action:Action,phase:Phase,reason:Option<Reason>}
#[derive(Debug)] struct Connection{seq:u64,at:Option<u64>,link:Link,duration_ms:Option<u64>}
#[derive(Default,Debug)] pub(super) struct Journal{serial:u64,events:VecDeque<Activity>,links:VecDeque<Connection>,last_link:Option<Link>,outage:Option<(u64,Instant)>,pending:Option<(u64,Action)>,retry_faults:u32,control_failures:u32}
impl Journal{
 fn next(&mut self)->u64{self.serial=self.serial.saturating_add(1);self.serial}
 fn settle_pending(&mut self,phase:Phase)->bool{let Some((seq,_))=self.pending.take()else{return false};if let Some(row)=self.events.iter_mut().find(|r|r.seq==seq){row.phase=phase;} true}
 pub(super) fn queued(&mut self,cmd:&str,muted:Option<bool>,reason:Option<Reason>)->bool{let Some(action)=Action::wire(cmd,muted)else{return false};self.settle_pending(Phase::Unknown);let seq=self.next();if self.events.len()==AC{self.events.pop_front();}self.events.push_back(Activity{seq,at:now(),action,phase:Phase::Queued,reason:reason.filter(|r|r.action()==action)});self.pending=Some((seq,action));true}
 pub(super) fn transport(&mut self,volume:bool,ok:bool)->bool{if !self.pending.is_some_and(|(_,a)|a.volume()==volume){return false}self.settle_pending(if ok{Phase::Accepted}else{Phase::Failed});self.control_failures=if ok{0}else{self.control_failures.saturating_add(1)};true}
 pub(super) fn reset(&mut self)->bool{self.settle_pending(Phase::Unknown)}
 pub(super) fn connection(&mut self,connected:bool,reason:&str,retries:u32)->bool{self.connection_at(connected,reason,retries,None)}
 fn connection_at(&mut self,connected:bool,reason:&str,retries:u32,at:Option<Instant>)->bool{
  let link=Link::from(connected,reason);let faults=if matches!(link,Link::Network|Link::Auth){retries}else{0};let changed=self.retry_faults!=faults;self.retry_faults=faults;
  if self.last_link==Some(link){return changed}
  let at=at.unwrap_or_else(Instant::now);
  let was_connected=self.last_link==Some(Link::Connected);self.last_link=Some(link);let seq=self.next();
  if self.links.len()==CC{if let Some(old)=self.links.pop_front(){if self.outage.is_some_and(|(start,_)|start==old.seq){self.outage=None;}}}
  let duration_ms=if connected{self.outage.take().and_then(|(_,start)|at.checked_duration_since(start)).map(|d|d.as_millis()).filter(|&ms|ms<=MAX_DISCONNECT_MS).map(|ms|ms as u64)}else{if was_connected{self.outage=Some((seq,at));}None};
  self.links.push_back(Connection{seq,at:now(),link,duration_ms});true
 }
 fn activity(r:&Activity)->Value{let mut v=json!({"seq":r.seq,"at":r.at,"action":r.action.label(),"phase":r.phase.label()});if let Some(reason)=r.reason{v["reason"]=json!(reason.label());}v}
 fn link(r:&Connection)->Value{let mut v=json!({"seq":r.seq,"at":r.at,"state":r.link.label()});if let Some(ms)=r.duration_ms{v["duration_ms"]=json!(ms);}v}
 pub(super) fn publish(&self,s:&mut Value){let state=if self.retry_faults>=3||self.control_failures>=3{"attention"}else{match self.last_link{Some(Link::Connected)=>"connected",Some(Link::Offline)=>"offline",Some(Link::Network|Link::Auth)=>"retrying",_=>"unknown"}};s["observability_summary"]=json!({"schema":1,"health":state,"connection_failures":self.retry_faults,"control_failures":self.control_failures,"latest":self.events.back().map(Self::activity)});s["_observability_history"]=json!({"schema":1,"activity":self.events.iter().map(Self::activity).collect::<Vec<_>>(),"connections":self.links.iter().map(Self::link).collect::<Vec<_>>()});}
}
#[cfg(test)]mod tests{use super::*;
#[test]fn bounds_and_no_claim_of_ack(){let mut j=Journal::default();for _ in 0..100{assert!(j.queued("skipAd",None,None));assert!(j.transport(false,true));}let mut s=json!({});j.publish(&mut s);assert_eq!(s["_observability_history"]["activity"].as_array().unwrap().len(),16);assert_eq!(s["observability_summary"]["latest"]["phase"],"transport_accepted");assert!(!s.to_string().contains("confirmed"));}
#[test]fn exact_group_and_reset(){let mut j=Journal::default();j.queued("setVolume",Some(true),None);assert!(!j.transport(false,true));assert!(j.reset());assert!(!j.transport(true,true));let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["latest"]["phase"],"outcome_unknown");}
#[test]fn health_and_dedupe(){let mut j=Journal::default();j.connection(false,"offline",300);assert_eq!(j.retry_faults,0);for n in 1..5{j.connection(false,"network_error",n);}assert_eq!(j.links.len(),2);let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"attention");j.connection(true,"SECRET",0);j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"connected");assert!(!s.to_string().contains("SECRET"));}
#[test]fn error_recovery(){let mut j=Journal::default();j.connection(true,"",0);for _ in 0..3{j.queued("seekTo",None,None);j.transport(false,false);}let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"attention");j.queued("seekTo",None,None);j.transport(false,true);j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"connected");}
#[test]fn reconnect_duration_from_observed_outage_only(){
 use std::time::Duration;let mut j=Journal::default();let t=Instant::now();
 j.connection_at(false,"offline",1,Some(t));j.connection_at(true,"",0,Some(t+Duration::from_secs(1)));assert_eq!(j.links.back().unwrap().duration_ms,None);
 j.connection_at(false,"offline",1,Some(t+Duration::from_secs(2)));j.connection_at(false,"offline",2,Some(t+Duration::from_secs(3)));j.connection_at(false,"network_error",3,Some(t+Duration::from_secs(4)));j.reset();
 j.connection_at(true,"",0,Some(t+Duration::from_millis(5500)));assert_eq!(j.links.back().unwrap().duration_ms,Some(3500));
 let mut s=json!({});j.publish(&mut s);assert_eq!(s["_observability_history"]["connections"].as_array().unwrap().last().unwrap()["duration_ms"],3500);
 j.connection_at(true,"",0,Some(t+Duration::from_secs(6)));assert_eq!(j.links.back().unwrap().duration_ms,Some(3500));
 j.connection_at(false,"offline",0,Some(t+Duration::from_secs(7)));j.connection_at(true,"",0,Some(t+Duration::from_secs(7)));assert_eq!(j.links.back().unwrap().duration_ms,Some(0));
}
#[test]fn duration_omitted_if_history_truncated_or_over_bound(){
 use std::time::Duration;let mut j=Journal::default();let t=Instant::now();j.connection_at(true,"",0,Some(t));j.connection_at(false,"offline",1,Some(t));
 for n in 0..CC{j.connection_at(false,if n%2==0{"network_error"}else{"auth_error"},1,Some(t));}
 j.connection_at(true,"",0,Some(t+Duration::from_secs(10)));assert_eq!(j.links.back().unwrap().duration_ms,None);assert_eq!(j.links.len(),CC);
 j.connection_at(false,"offline",1,Some(t));j.connection_at(true,"",0,Some(t+Duration::from_secs(31*86400)));assert_eq!(j.links.back().unwrap().duration_ms,None);
}
#[test]fn admission_reason_is_typed_and_survives_transport(){
 let mut j=Journal::default();j.queued("setVolume",Some(true),Some(Reason::Advertisement));j.transport(true,true);
 let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["latest"]["reason"],"advertisement");assert_eq!(s["observability_summary"]["latest"]["phase"],"transport_accepted");
 j.queued("skipAd",None,Some(Reason::MainContent));j.publish(&mut s);assert!(s["observability_summary"]["latest"].get("reason").is_none());
}
}
