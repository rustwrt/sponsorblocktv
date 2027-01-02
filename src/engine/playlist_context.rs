// SPDX-License-Identifier: GPL-3.0-or-later
//! Private, bounded receiver playlist evidence. No network, persistence,
//! secret/config export, playback action or public raw values. PL-like is
//! not proof of a public playlist or actual queue order. This model is
//! intentionally not an admission source until an authorized official API
//! contract and verified playlist response exist.
use serde_json::Value;
use std::time::{Duration,Instant};
const TTL:Duration=Duration::from_secs(300);
fn video(s:&str)->bool{s.len()==11&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn token(s:&str)->bool{(3..=128).contains(&s.len())&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn list(s:&str)->bool{s.len()>=10&&token(s)}
fn input<'a>(v:&'a Value,k:&str,check:fn(&str)->bool)->Result<Option<&'a str>,()>{
    match v.get(k){None=>Ok(None),Some(v)=>v.as_str().filter(|s|check(s)).map(Some).ok_or(())}
}
fn index(v:&Value)->Option<u32>{
    let n=v.as_u64().or_else(||v.as_str().filter(|s|!s.is_empty()&&s.len()<=5&&s.bytes().all(|b|b.is_ascii_digit())).and_then(|s|s.parse().ok()))?;
    (n<=5000).then_some(n as u32)
}
fn bit(v:&Value)->Option<bool>{
    v.as_bool().or_else(||match v.as_str(){Some("1"|"true")=>Some(true),Some("0"|"false")=>Some(false),_=>match v.as_u64(){Some(1)=>Some(true),Some(0)=>Some(false),_=>None}})
}
fn positive(v:&Value)->bool{
    let p=v["currentTime"].as_f64().or_else(||v["currentTime"].as_str().and_then(|s|s.parse().ok()));
    (matches!(v["state"].as_i64(),Some(1|2))||matches!(v["state"].as_str(),Some("1"|"2")))&&p.is_some_and(|n:f64|n.is_finite()&&n>=0.)
}
fn fresh(t:Instant)->bool{t.elapsed()<TTL}
struct Entry{
    generation:u64,video:String,list:Option<String>,index:Option<u32>,first:Option<String>,
    cpn:Option<String>,positive:bool,shuffle:Option<bool>,looped:Option<bool>,
    at:Instant,list_at:Option<Instant>,playlist_at:Option<Instant>,mode_at:Option<Instant>,
}
impl Entry{
    fn new(generation:u64,video:&str)->Self{Self{generation,video:video.into(),list:None,index:None,first:None,cpn:None,positive:false,shuffle:None,looped:None,at:Instant::now(),list_at:None,playlist_at:None,mode_at:None}}
    fn matches(&self,generation:u64,video:&str)->bool{self.generation==generation&&self.video==video&&self.fresh()}
    fn fresh(&self)->bool{fresh(self.at)&&self.list_at.is_none_or(fresh)&&self.playlist_at.is_none_or(fresh)&&self.mode_at.is_none_or(fresh)}
}
#[derive(Default)]
pub(super) struct Context{current:Option<Entry>,pending:Option<Entry>,queue_id:Option<String>}
impl Context{
    pub(super) fn clear(&mut self){self.current=None;self.pending=None;self.queue_id=None;}
    fn expire(&mut self){
        if self.current.as_ref().is_some_and(|e|!e.fresh()){self.current=None;}
        if self.pending.as_ref().is_some_and(|e|!e.fresh()){self.pending=None;}
    }
    // A list-only notification may signal replacement but never confirms
    // current media. Missing fields are normal partial reports.
    pub(super) fn unproven(&mut self,name:&str,d:&Value){
        if matches!(name,"nowPlaying"|"onStateChange"){
            if let Some(raw)=d.get("listId"){
                let old=self.current.as_ref().and_then(|e|e.list.as_deref());
                if raw.as_str().filter(|x|list(x)).is_none_or(|x|Some(x)!=old){self.current=None;self.pending=None;}
            }
        }
    }
    /// Observe only existing receiver events after normal state update.
    /// Return true solely for positive matching CPN without a video ID.
    pub(super) fn observe(&mut self,name:&str,d:&Value,generation:u64,current:&str,pending:&str,connected:bool,ad:bool)->bool{
        if !connected{self.clear();return false;}
        self.expire();
        if self.current.as_ref().is_some_and(|e|!e.matches(generation,current)){self.current=None;}
        // A receiver pending target can change via navigation events without
        // playlistModified. Revoke the old seed immediately, except for the
        // exact explicit one-generation transition where Player cleared it.
        if self.pending.as_ref().is_some_and(|e|{
            if e.generation==generation{e.video!=pending}
            else{!(e.generation.wrapping_add(1)==generation&&e.video==current&&pending.is_empty()&&
                matches!(name,"nowPlaying"|"onStateChange")&&d["videoId"].as_str()==Some(current))}
        }){self.pending=None;}
        if name=="loungeStatus"{
            match input(d,"queueId",token){
                Ok(Some(id))=>{
                    if self.queue_id.as_deref().is_some_and(|old|old!=id){self.current=None;self.pending=None;}
                    if self.queue_id.as_deref()!=Some(id){self.queue_id=Some(id.into());}
                }
                Ok(None)=>{},Err(())=>self.clear(),
            }
            return false;
        }
        if matches!(name,"playlistModified"|"onPlaylistModified"|"nowPlayingPlaylist"){
            // A reported modification invalidates old index/mode/order.
            self.current=None;self.pending=None;
            let (Some(id),Ok(Some(list_id)),Some(idx),Ok(Some(first)))=(d["videoId"].as_str().filter(|s|video(s)),
                input(d,"listId",list),index(&d["currentIndex"]),input(d,"firstVideoId",video))else{return false};
            let mut e=Entry::new(generation,id);e.list=Some(list_id.into());e.list_at=Some(Instant::now());e.index=Some(idx);e.first=Some(first.into());e.playlist_at=Some(Instant::now());
            if id==current{self.current=Some(e);}else if id==pending{self.pending=Some(e);}
            return false;
        }
        if name=="onPlaylistModeChanged"{
            if let Some(e)=self.current.as_mut().filter(|e|e.matches(generation,current)&&e.list.is_some()){
                e.shuffle=bit(&d["shuffleEnabled"]);e.looped=bit(&d["loopEnabled"]);
                e.mode_at=(e.shuffle.is_some()&&e.looped.is_some()).then(Instant::now);
            }else if let Some(e)=self.pending.as_mut().filter(|e|e.generation==generation&&e.video==pending&&fresh(e.at)){
                e.shuffle=bit(&d["shuffleEnabled"]);e.looped=bit(&d["loopEnabled"]);
                e.mode_at=(e.shuffle.is_some()&&e.looped.is_some()).then(Instant::now);
            }
            return false;
        }
        if !matches!(name,"nowPlaying"|"onStateChange"){return false;}
        if ad{return false;}
        let direct=d.get("videoId").and_then(Value::as_str).filter(|x|video(x)&&*x==current);
        if d.get("videoId").is_some()&&direct.is_none(){self.current=None;self.pending=None;return false;}
        let list_id=match input(d,"listId",list){Ok(v)=>v,Err(())=>{self.current=None;self.pending=None;return false;}};
        let cpn=match input(d,"cpn",token){Ok(v)=>v,Err(())=>{self.current=None;self.pending=None;return false;}};
        if let Some(id)=direct{
            if self.pending.as_ref().is_some_and(|e|e.generation.wrapping_add(1)==generation&&e.video==id&&fresh(e.at)){
                self.current=self.pending.take().map(|mut e|{e.generation=generation;e});
            }else if self.pending.as_ref().is_some_and(|e|e.generation!=generation||e.video!=id){self.pending=None;}
            if self.current.as_ref().is_some_and(|e|!e.matches(generation,id)||
                list_id.is_some_and(|v|e.list.as_deref().is_some_and(|old|old!=v))||
                cpn.is_some_and(|v|e.cpn.as_deref().is_some_and(|old|old!=v))){self.current=None;}
            let e=self.current.get_or_insert_with(||Entry::new(generation,id));
            if let Some(v)=list_id{if e.list.as_deref()!=Some(v){e.list=Some(v.into());}e.list_at=Some(Instant::now());}
            if let Some(v)=cpn{if e.cpn.as_deref()!=Some(v){e.cpn=Some(v.into());}}
            e.at=Instant::now();e.positive=positive(d);
            return false;
        }
        if let Some(e)=self.current.as_mut().filter(|e|e.matches(generation,current)){
            if list_id.is_some_and(|id|e.list.as_deref()!=Some(id))||cpn.is_some_and(|c|e.cpn.as_deref()!=Some(c)){
                self.current=None;self.pending=None;return false;
            }
            if cpn.is_some()&&positive(d){e.positive=true;e.at=Instant::now();return true;}
        }
        false
    }
    /// Only diagnostic candidate shape. A future official read must also
    /// validate playlist response/current position/order before any lookup.
    pub(super) fn ready(&mut self,generation:u64,current:&str,pending:&str,playing:bool)->bool{
        self.expire();pending.is_empty()&&playing&&self.current.as_ref().is_some_and(|e|e.matches(generation,current)&&e.positive&&e.cpn.is_some()&&
            e.list.as_ref().is_some_and(|id|id.starts_with("PL"))&&e.index.is_some()&&e.first.is_some()&&
            e.playlist_at.is_some_and(fresh)&&e.shuffle==Some(false)&&e.looped==Some(false)&&e.mode_at.is_some_and(fresh)&&
            (e.index!=Some(0)||e.first.as_deref()==Some(current)))
    }
}
#[cfg(test)]mod tests{
 use super::*;use serde_json::json;
 const A:&str="abcdefghijk";const B:&str="01234567890";
 fn playlist(id:&str,list:&str)->Value{json!({"videoId":id,"listId":list,"currentIndex":"0","firstVideoId":id})}
 #[test]fn private_context_requires_same_generation_cpn_index_and_explicit_order(){
   let mut c=Context::default();c.observe("playlistModified",&playlist(A,"PL_fixture_list"),1,A,"",true,false);
   c.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":"false","loopEnabled":"false"}),1,A,"",true,false);
   c.observe("nowPlaying",&json!({"videoId":A,"state":"3","currentTime":"0","cpn":"fixture_nonce","listId":"PL_fixture_list"}),1,A,"",true,false);
   assert!(!c.ready(1,A,"",true));
   assert!(c.observe("onStateChange",&json!({"state":"1","currentTime":"1","cpn":"fixture_nonce"}),1,A,"",true,false));
   assert!(c.ready(1,A,"",true));assert!(!c.ready(2,A,"",true));assert!(!c.ready(1,B,"",true));
   c.observe("onStateChange",&json!({"state":"1","currentTime":"2","cpn":"different_nonce"}),1,A,"",true,false);
   assert!(!c.ready(1,A,"",true));
 }
 #[test]fn pending_seed_crosses_only_matching_generation_and_opaque_or_shuffled_never_ready(){
   let mut c=Context::default();
   c.observe("playlistModified",&playlist(B,"PL_fixture_list"),1,A,B,true,false);
   c.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":"false","loopEnabled":"false"}),1,A,B,true,false);
   c.observe("nowPlaying",&json!({"videoId":B,"state":"1","currentTime":"1","cpn":"fixture_nonce","listId":"PL_fixture_list"}),2,B,"",true,false);
   assert!(c.ready(2,B,"",true));
   c.observe("loungeStatus",&json!({"queueId":"queue_one"}),2,B,"",true,false);
   c.observe("loungeStatus",&json!({"queueId":"queue_two"}),2,B,"",true,false);assert!(!c.ready(2,B,"",true));
   for (list,shuffle) in [("RQ_fixture_list",false),("PL_fixture_list",true)]{
      c.observe("playlistModified",&playlist(B,list),2,B,"",true,false);
      c.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":shuffle,"loopEnabled":false}),2,B,"",true,false);
      c.observe("nowPlaying",&json!({"videoId":B,"state":"1","currentTime":"1","cpn":"fixture_nonce","listId":list}),2,B,"",true,false);
      assert!(!c.ready(2,B,"",true));
   }
   c.clear();assert!(!c.ready(2,B,"",true));
 }
 #[test]fn divergent_pending_target_revokes_seed_and_pending_disables_ready(){
   let mut c=Context::default();
   c.observe("playlistModified",&playlist(A,"PL_fixture_list"),1,A,"",true,false);
   c.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":false,"loopEnabled":false}),1,A,"",true,false);
   c.observe("nowPlaying",&json!({"videoId":A,"state":"1","currentTime":"1","cpn":"fixture_nonce","listId":"PL_fixture_list"}),1,A,"",true,false);
   assert!(c.ready(1,A,"",true));
   c.observe("hasPreviousNextChanged",&json!({"videoId":B,"hasNext":true}),1,A,B,true,false);
   assert!(!c.ready(1,A,B,true));
   c.observe("playlistModified",&playlist(B,"PL_fixture_list"),1,A,B,true,false);
   c.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":false,"loopEnabled":false}),1,A,B,true,false);
   assert!(c.pending.is_some());
   let divergent="ABCDEFGHIJK";
   c.observe("hasPreviousNextChanged",&json!({"videoId":divergent,"hasNext":true}),1,A,divergent,true,false);
   assert!(c.pending.is_none());
   c.observe("nowPlaying",&json!({"videoId":B,"state":"1","currentTime":"1","cpn":"fixture_nonce","listId":"PL_fixture_list"}),2,B,"",true,false);
   assert!(!c.ready(2,B,"",true));
 }
 #[test]fn stale_or_unproven_list_change_revokes_private_context(){
   let mut c=Context::default();c.observe("playlistModified",&playlist(A,"PL_fixture_list"),1,A,"",true,false);
   c.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":false,"loopEnabled":false}),1,A,"",true,false);
   c.observe("nowPlaying",&json!({"videoId":A,"state":"1","currentTime":"1","cpn":"fixture_nonce","listId":"PL_fixture_list"}),1,A,"",true,false);
   assert!(c.ready(1,A,"",true));c.current.as_mut().unwrap().playlist_at=Some(Instant::now()-Duration::from_secs(301));assert!(!c.ready(1,A,"",true));assert!(c.current.is_none());
   c.unproven("nowPlaying",&json!({"listId":"PL_other_list"}));assert!(c.current.is_none());
   c.observe("playlistModified",&playlist(B,"PL_fixture_list"),1,A,B,true,false);
   c.observe("nowPlaying",&json!({"videoId":A,"state":"1","currentTime":"1","cpn":"fixture_nonce"}),2,A,"",true,false);
   assert!(!c.ready(2,A,"",true));assert!(c.pending.is_none());
 }
}
