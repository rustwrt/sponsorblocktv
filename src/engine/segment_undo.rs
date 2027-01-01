// SPDX-License-Identifier: GPL-3.0-or-later
//! Scoped undo of one positively confirmed automatic seek.
//! Transport result and fresh same-video receiver evidence are both required;
//! the UI receives no target video identity, and storage is process-local.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Epoch(pub(super) u64);
#[derive(Clone,Debug)]
struct Interval { epoch:Epoch, video:String, start:f64, from:f64, to:f64 }
#[derive(Clone,Debug)]
struct Candidate { interval:Interval, sent_ms:u64, transport_ok:bool, receiver_ok:bool }
#[derive(Clone,Debug)]
struct Confirmed {interval:Interval, expires_ms:u64}
#[derive(Clone,Debug)]
struct Bypass { interval:Interval, expires_ms:u64, landed:bool, transport_settled:bool }
#[derive(Default,Debug)]
pub(super) struct UndoWindow { pending:Option<Candidate>, confirmed:Option<Confirmed>, bypass:Option<Bypass> }
use std::{sync::OnceLock,time::Instant};
static ORIGIN:OnceLock<Instant>=OnceLock::new();
pub(super) fn now_ms()->u64{ORIGIN.get_or_init(Instant::now).elapsed().as_millis().min(u64::MAX as u128) as u64}
const CONFIRM_MS:u64=5_000;
const UNDO_MS:u64=12_000;
const BYPASS_MAX_MS:u64=600_000;
fn valid_video(v:&str)->bool{v.len()==11&&v.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn valid_bounds(a:f64,b:f64)->bool{a.is_finite()&&b.is_finite()&&a>=0.&&b>a+0.3&&b<=604800.}
fn same(i:&Interval,e:Epoch,v:&str)->bool{i.epoch==e&&i.video==v}
impl UndoWindow {
    pub(super) fn invalidate(&mut self){*self=Self::default();}
    pub(super) fn begin_auto(&mut self,e:Epoch,v:&str,start:f64,from:f64,to:f64,offset:f64,now:u64)->bool{
        self.pending=None;self.confirmed=None;
        // The automatic seek may start before the actual segment because
        // this TV has a positive timing offset, in seconds. Preserve its
        // real dispatch origin while bounding early eligibility by precisely
        // the configured adjustment; the bypass still matches the original
        // unmodified segment bounds. Negative offsets do not widen it.
        if !offset.is_finite()||!valid_video(v)||!valid_bounds(start,to)||!valid_bounds(from,to)
            ||from<(start-offset.max(0.)-0.5).max(0.){return false}
        self.pending=Some(Candidate{interval:Interval{epoch:e,video:v.into(),start,from,to},sent_ms:now,transport_ok:false,receiver_ok:false});
        true
    }
    // This must be invoked for the exact automatic seek transport result,
    // never for an unrelated mute, advertisement skip or manual command.
    pub(super) fn auto_transport(&mut self,e:Epoch,v:&str,ok:bool,now:u64){
        if let Some(p)=self.pending.as_mut(){
            if same(&p.interval,e,v)&&ok&&now.saturating_sub(p.sent_ms)<CONFIRM_MS{
                p.transport_ok=true;
                if p.receiver_ok{let i=p.interval.clone();self.confirmed=Some(Confirmed{interval:i,expires_ms:now.saturating_add(UNDO_MS)});self.pending=None;}
                return
            }
        }
        self.pending=None;
    }
    pub(super) fn observe_auto(&mut self,e:Epoch,v:&str,pos:f64,now:u64,explicit_non_ad:bool)->bool{
        let Some(p)=self.pending.as_mut()else{return false};
        if !explicit_non_ad||!same(&p.interval,e,v)||!pos.is_finite()||now.saturating_sub(p.sent_ms)>=CONFIRM_MS{self.pending=None;return false}
        let i=&p.interval;
        // Reject natural progression and unrelated positions.
        if !(pos>=i.to-0.5&&pos<=i.to+3.&&i.from+(now.saturating_sub(p.sent_ms) as f64)/1000.<i.to-0.5){return false}
        p.receiver_ok=true;
        if p.transport_ok{self.confirmed=Some(Confirmed{interval:i.clone(),expires_ms:now.saturating_add(UNDO_MS)});self.pending=None;true}else{false}
    }
    pub(super) fn available(&self,e:Epoch,v:&str,pos:f64,now:u64,fresh:bool)->bool{
        fresh&&pos.is_finite()&&self.confirmed.as_ref().is_some_and(|c|same(&c.interval,e,v)&&now<c.expires_ms&&pos>=c.interval.to-0.5&&pos<=c.interval.to+12.)
    }
    pub(super) fn target(&self,e:Epoch,v:&str,pos:f64,now:u64,fresh:bool)->Option<f64>{self.available(e,v,pos,now,fresh).then(||self.confirmed.as_ref().unwrap().interval.from)}
    // Consume one offer before dispatch; never accept a caller-supplied seek
    // location and never silently replay after transport failure.
    pub(super) fn take(&mut self,e:Epoch,v:&str,pos:f64,now:u64,fresh:bool,lower:f64,upper:f64)->Option<f64>{
        if !self.available(e,v,pos,now,fresh){return None}
        let c=self.confirmed.take()?;
        let i=c.interval;
        if !lower.is_finite()||!upper.is_finite()||i.from<lower||i.to>upper{return None}
        let from=i.from;
        self.bypass=Some(Bypass{interval:i,expires_ms:now.saturating_add(BYPASS_MAX_MS),landed:false,transport_settled:false});
        Some(from)
    }
    pub(super) fn undo_transport_failed(&mut self){self.bypass=None;}
    pub(super) fn undo_transport(&mut self,ok:bool){
        if let Some(b)=self.bypass.as_mut(){
            // The writer can report a lost HTTP response after the same-TV,
            // same-video receiver has already positively confirmed the
            // return. That verified landing must retain its exact-segment
            // protection; otherwise we immediately auto-skip watched content
            // again. This does NOT turn transport failure into success or
            // confirm an unobserved landing. Failure before positive receiver
            // evidence retains the previous fail-closed behavior.
            if ok||b.landed{b.transport_settled=true;return}
        }
        if !ok{self.undo_transport_failed();}
    }
    // Only positively acknowledged return seek activates protection. A
    // pending return is handled by the existing manual-command lock.
    // The Player must use this same positive-evidence predicate before
    // completing its manual command; a premature position sample must not
    // claim success, clear the command lock, or discard the pending return.
    pub(super) fn return_matches(&self,e:Epoch,v:&str,pos:f64,now:u64)->bool{
        self.bypass.as_ref().is_some_and(|b|same(&b.interval,e,v)&&pos.is_finite()
            &&now<b.expires_ms&&pos>=b.interval.from-0.5&&pos<=b.interval.from+2.0)
    }
    pub(super) fn confirm_return(&mut self,e:Epoch,v:&str,pos:f64,now:u64)->bool{
        if !self.return_matches(e,v,pos,now){self.bypass=None;return false}
        let Some(b)=self.bypass.as_mut()else{return false};
        b.landed=true;true
    }
    // Bypass only this interval, never overlapping distinct segments or
    // future videos. Explicit navigation/ad/reset invalidates the window.
    pub(super) fn bypasses(&mut self,e:Epoch,v:&str,pos:f64,segment_start:f64,segment_end:f64,now:u64)->bool{
        let Some(b)=self.bypass.as_ref()else{return false};
        let i=&b.interval;
        if !same(i,e,v)||!pos.is_finite()||now>=b.expires_ms||pos>=i.to-0.3||pos<i.from-0.5{self.bypass=None;return false}
        b.landed&&b.transport_settled&&(segment_start-i.start).abs()<0.01&&(segment_end-i.to).abs()<0.01
    }
}
#[cfg(test)]mod tests{
 use super::*;
 const V:&str="abc123def45";
 const W:&str="zzz123def45";
 fn confirmed()->UndoWindow{let mut u=UndoWindow::default();assert!(u.begin_auto(Epoch(1),V,9.5,10.,50.,0.,100));u.auto_transport(Epoch(1),V,true,120);assert!(u.observe_auto(Epoch(1),V,50.,300,true));u}
 #[test]fn requires_exact_transport_and_positive_position(){
   let mut u=UndoWindow::default();u.begin_auto(Epoch(1),V,9.5,10.,50.,0.,0);assert!(!u.observe_auto(Epoch(1),V,50.,10,true));u.auto_transport(Epoch(1),V,false,11);assert!(!u.observe_auto(Epoch(1),V,50.,12,true));assert!(!u.available(Epoch(1),V,50.,12,true));
 }
 #[test]fn receiver_before_transport_is_not_lost_or_accepted_early(){let mut u=UndoWindow::default();u.begin_auto(Epoch(1),V,9.5,10.,50.,0.,0);assert!(!u.observe_auto(Epoch(1),V,50.,100,true));assert!(!u.available(Epoch(1),V,50.,101,true));u.auto_transport(Epoch(1),V,true,150);assert!(u.available(Epoch(1),V,50.,151,true));}
 #[test]fn cannot_offer_on_other_epoch_video_ad_or_stale(){
   let mut u=confirmed();assert!(!u.available(Epoch(2),V,50.,400,true));assert!(!u.available(Epoch(1),W,50.,400,true));assert!(!u.available(Epoch(1),V,50.,400,false));assert!(!u.available(Epoch(1),V,50.,12300,true));u.invalidate();assert!(!u.available(Epoch(1),V,50.,400,true));
 }
 #[test]fn one_use_and_exact_segment_bypass(){
   let mut u=confirmed();assert_eq!(u.take(Epoch(1),V,51.,500,true,0.,100.),Some(10.));assert_eq!(u.take(Epoch(1),V,51.,501,true,0.,100.),None);assert!(!u.bypasses(Epoch(1),V,10.,9.5,50.,510));assert!(u.confirm_return(Epoch(1),V,10.2,520));u.undo_transport(true);assert!(u.bypasses(Epoch(1),V,12.,9.5,50.,1000));assert!(!u.bypasses(Epoch(1),V,12.,9.5,55.,1000));assert!(!u.bypasses(Epoch(1),V,12.,8.,50.,1000));assert!(!u.bypasses(Epoch(1),V,50.,9.5,50.,1001));assert!(!u.bypasses(Epoch(1),V,12.,9.5,50.,1002));
 }
 #[test]fn bounds_and_failed_return_fail_closed(){
   let mut u=confirmed();assert!(u.take(Epoch(1),V,51.,500,true,11.,100.).is_none());let mut u=confirmed();u.take(Epoch(1),V,51.,500,true,0.,100.);u.undo_transport_failed();assert!(!u.confirm_return(Epoch(1),V,10.,600));
 }
 #[test]fn matching_return_before_lost_response_retains_only_the_exact_bypass(){
   let e=Epoch(1);let mut u=confirmed();
   assert_eq!(u.take(e,V,51.,500,true,0.,100.),Some(10.));
   assert!(u.confirm_return(e,V,10.,520));
   assert!(!u.bypasses(e,V,10.,9.5,50.,521)); // writer not settled yet
   u.undo_transport(false);
   assert!(u.bypasses(e,V,11.,9.5,50.,530));
   assert!(!u.bypasses(e,V,11.,9.5,51.,530)); // cannot bypass another interval
   u.invalidate();u.undo_transport(false);
   assert!(!u.bypasses(e,V,11.,9.5,50.,540)); // no stale resurrection
   let mut u=confirmed();assert_eq!(u.take(e,V,51.,500,true,0.,100.),Some(10.));
   u.undo_transport(false); // no positive receiver evidence before failure
   assert!(!u.return_matches(e,V,10.,520));assert!(!u.confirm_return(e,V,10.,520));
   assert!(!u.bypasses(e,V,10.,9.5,50.,530));
 }
 #[test]fn configured_positive_offset_preserves_pre_segment_origin_and_exact_bypass(){
   let mut u=UndoWindow::default();let e=Epoch(1);
   assert!(!u.begin_auto(e,V,10.,8.,50.,0.,0));
   assert!(!u.begin_auto(e,V,10.,8.,50.,-2.,0));
   assert!(!u.begin_auto(e,V,10.,7.,50.,2.,0));
   assert!(!u.begin_auto(e,V,10.,8.,50.,f64::NAN,0));
   assert!(u.begin_auto(e,V,10.,8.,50.,2.,100));
   u.auto_transport(e,V,true,120);assert!(u.observe_auto(e,V,50.,300,true));
   assert_eq!(u.take(e,V,50.,500,true,0.,100.),Some(8.));
   assert!(!u.return_matches(e,V,7.,510));
   assert!(!u.return_matches(e,W,8.,510));
   assert!(!u.bypasses(e,V,8.,10.,50.,510));
   assert!(u.return_matches(e,V,8.,520));assert!(u.confirm_return(e,V,8.,520));
   u.undo_transport(true);assert!(u.bypasses(e,V,8.,10.,50.,530));
   assert!(!u.bypasses(e,V,8.,9.5,50.,530));
 }
 #[test]fn natural_progress_or_ad_not_a_confirmation(){
   let mut u=UndoWindow::default();u.begin_auto(Epoch(1),V,9.5,10.,11.,0.,0);u.auto_transport(Epoch(1),V,true,10);assert!(!u.observe_auto(Epoch(1),V,11.,900,true));let mut u=UndoWindow::default();u.begin_auto(Epoch(1),V,9.5,10.,50.,0.,0);u.auto_transport(Epoch(1),V,true,10);assert!(!u.observe_auto(Epoch(1),V,50.,100,false));
 }
}
