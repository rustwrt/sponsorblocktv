// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{json,Value};
use std::{collections::VecDeque,time::{SystemTime,UNIX_EPOCH}};
const AC:usize=16; const CC:usize=12;
fn now()->Option<u64>{SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d|d.as_secs()).filter(|n|(1577836800..=4102444800).contains(n))}
#[derive(Clone,Copy,PartialEq,Eq,Debug)] enum Action{SkipAd,SkipSegment,Mute,Restore,Autoplay}
impl Action{fn wire(cmd:&str,muted:Option<bool>)->Option<Self>{match (cmd,muted){("skipAd",_)=>Some(Self::SkipAd),("seekTo",_)=>Some(Self::SkipSegment),("setVolume",Some(true))=>Some(Self::Mute),("setVolume",Some(false))=>Some(Self::Restore),("setAutoplayMode",_)=>Some(Self::Autoplay),_=>None}}fn label(self)->&'static str{match self{Self::SkipAd=>"skip_ad",Self::SkipSegment=>"skip_segment",Self::Mute=>"mute",Self::Restore=>"restore_audio",Self::Autoplay=>"autoplay"}}fn volume(self)->bool{matches!(self,Self::Mute|Self::Restore)}}
#[derive(Clone,Copy,PartialEq,Eq,Debug)] enum Phase{Queued,Accepted,Failed,Unknown}
impl Phase{fn label(self)->&'static str{match self{Self::Queued=>"queued",Self::Accepted=>"transport_accepted",Self::Failed=>"transport_failed",Self::Unknown=>"outcome_unknown"}}}
#[derive(Clone,Copy,PartialEq,Eq,Debug)] enum Link{Connected,Offline,Network,Auth,Unknown}
impl Link{fn from(connected:bool,reason:&str)->Self{if connected{Self::Connected}else{match reason{"offline"=>Self::Offline,"network_error"=>Self::Network,"auth_error"=>Self::Auth,_=>Self::Unknown}}}fn label(self)->&'static str{match self{Self::Connected=>"connected",Self::Offline=>"offline",Self::Network=>"network_error",Self::Auth=>"auth_error",Self::Unknown=>"unknown"}}}
#[derive(Debug)] struct Activity{seq:u64,at:Option<u64>,action:Action,phase:Phase}
#[derive(Debug)] struct Connection{seq:u64,at:Option<u64>,link:Link}
#[derive(Default,Debug)] pub(super) struct Journal{serial:u64,events:VecDeque<Activity>,links:VecDeque<Connection>,last_link:Option<Link>,pending:Option<(u64,Action)>,retry_faults:u32,control_failures:u32}
impl Journal{
 fn next(&mut self)->u64{self.serial=self.serial.saturating_add(1);self.serial}
 fn settle_pending(&mut self,phase:Phase)->bool{let Some((seq,_))=self.pending.take()else{return false};if let Some(row)=self.events.iter_mut().find(|r|r.seq==seq){row.phase=phase;} true}
 pub(super) fn queued(&mut self,cmd:&str,muted:Option<bool>)->bool{let Some(action)=Action::wire(cmd,muted)else{return false};self.settle_pending(Phase::Unknown);let seq=self.next();if self.events.len()==AC{self.events.pop_front();}self.events.push_back(Activity{seq,at:now(),action,phase:Phase::Queued});self.pending=Some((seq,action));true}
 pub(super) fn transport(&mut self,volume:bool,ok:bool)->bool{if !self.pending.is_some_and(|(_,a)|a.volume()==volume){return false}self.settle_pending(if ok{Phase::Accepted}else{Phase::Failed});self.control_failures=if ok{0}else{self.control_failures.saturating_add(1)};true}
 pub(super) fn reset(&mut self)->bool{self.settle_pending(Phase::Unknown)}
 pub(super) fn connection(&mut self,connected:bool,reason:&str,retries:u32)->bool{let link=Link::from(connected,reason);let faults=if matches!(link,Link::Network|Link::Auth){retries}else{0};let changed=self.retry_faults!=faults;self.retry_faults=faults;if self.last_link==Some(link){return changed}self.last_link=Some(link);let seq=self.next();if self.links.len()==CC{self.links.pop_front();}self.links.push_back(Connection{seq,at:now(),link});true}
 fn activity(r:&Activity)->Value{json!({"seq":r.seq,"at":r.at,"action":r.action.label(),"phase":r.phase.label()})}
 pub(super) fn publish(&self,s:&mut Value){let state=if self.retry_faults>=3||self.control_failures>=3{"attention"}else{match self.last_link{Some(Link::Connected)=>"connected",Some(Link::Offline)=>"offline",Some(Link::Network|Link::Auth)=>"retrying",_=>"unknown"}};s["observability_summary"]=json!({"schema":1,"health":state,"connection_failures":self.retry_faults,"control_failures":self.control_failures,"latest":self.events.back().map(Self::activity)});s["_observability_history"]=json!({"schema":1,"activity":self.events.iter().map(Self::activity).collect::<Vec<_>>(),"connections":self.links.iter().map(|r|json!({"seq":r.seq,"at":r.at,"state":r.link.label()})).collect::<Vec<_>>()});}
}
#[cfg(test)]mod tests{use super::*;
#[test]fn bounds_and_no_claim_of_ack(){let mut j=Journal::default();for _ in 0..100{assert!(j.queued("skipAd",None));assert!(j.transport(false,true));}let mut s=json!({});j.publish(&mut s);assert_eq!(s["_observability_history"]["activity"].as_array().unwrap().len(),16);assert_eq!(s["observability_summary"]["latest"]["phase"],"transport_accepted");assert!(!s.to_string().contains("confirmed"));}
#[test]fn exact_group_and_reset(){let mut j=Journal::default();j.queued("setVolume",Some(true));assert!(!j.transport(false,true));assert!(j.reset());assert!(!j.transport(true,true));let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["latest"]["phase"],"outcome_unknown");}
#[test]fn health_and_dedupe(){let mut j=Journal::default();j.connection(false,"offline",300);assert_eq!(j.retry_faults,0);for n in 1..5{j.connection(false,"network_error",n);}assert_eq!(j.links.len(),2);let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"attention");j.connection(true,"SECRET",0);j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"connected");assert!(!s.to_string().contains("SECRET"));}
#[test]fn error_recovery(){let mut j=Journal::default();j.connection(true,"",0);for _ in 0..3{j.queued("seekTo",None);j.transport(false,false);}let mut s=json!({});j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"attention");j.queued("seekTo",None);j.transport(false,true);j.publish(&mut s);assert_eq!(s["observability_summary"]["health"],"connected");}
}
