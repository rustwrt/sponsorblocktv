// SPDX-License-Identifier: GPL-3.0-or-later
//! Field-shape only diagnostics for optional metadata. No raw IDs, nonce,
//! titles, credentials, payloads, persistence, network or playback actions.
//! Prefix classes are syntax observations, NOT public playlist verification.
use serde_json::{json,Value};

const KEYS:[&str;41]=[
    "now_playing","state_change","playlist_modified","playlist_mode_changed","lounge_status",
    "list_missing","list_empty","list_invalid","list_pl_like","list_rq_like","list_other",
    "list_only_now_playing","index_missing","index_valid","index_invalid",
    "first_video_missing","first_video_valid","first_video_invalid","pl_index_first_shape",
    "cpn_missing","cpn_present","cpn_invalid","positive_cpn_without_video_id",
    "queue_id_missing","queue_id_present","queue_id_invalid",
    "shuffle_unknown","shuffle_off","shuffle_on","loop_unknown","loop_off","loop_on",
    "video_ids_omitted","video_ids_null","video_ids_empty","video_ids_valid","video_ids_invalid",
    "next_id_missing","next_id_valid","next_id_invalid","cpn_positive_match",
];
pub(super) struct Diagnostics{counts:[u32;KEYS.len()],dirty:bool}
impl Default for Diagnostics{fn default()->Self{Self{counts:[0;KEYS.len()],dirty:true}}}
fn video_id(s:&str)->bool{s.len()==11&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn token(s:&str)->bool{(3..=128).contains(&s.len())&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn bounded_token(value:Option<&Value>)->usize{
    match value{None|Some(Value::Null)=>0,Some(Value::String(s)) if s.is_empty()=>0,
        Some(Value::String(s)) if token(s)=>1,_=>2}
}
fn list_class(value:Option<&Value>)->usize{
    match value{None|Some(Value::Null)=>5,Some(Value::String(s)) if s.is_empty()=>6,
        Some(Value::String(s)) if token(s)&&s.len()>=10=>{
            if s.starts_with("PL"){8}else if s.starts_with("RQ"){9}else{10}
        },_=>7}
}
fn index(value:Option<&Value>)->usize{
    match value{
        None|Some(Value::Null)=>12,
        Some(Value::String(s)) if s.is_empty()=>12,
        Some(v)=>{
            let n=v.as_u64().or_else(||v.as_str().filter(|s|!s.is_empty()&&s.len()<=5&&s.bytes().all(|b|b.is_ascii_digit())).and_then(|s|s.parse().ok()));
            if n.is_some_and(|n|n<=5000){13}else{14}
        }
    }
}
fn id_class(value:Option<&Value>)->usize{
    match value{None|Some(Value::Null)=>0,Some(Value::String(s)) if s.is_empty()=>0,
        Some(Value::String(s)) if video_id(s)=>1,_=>2}
}
fn flag_class(value:Option<&Value>)->usize{
    match value{
        Some(Value::Bool(false))=>1,Some(Value::Bool(true))=>2,
        Some(Value::String(s)) if matches!(s.as_str(),"0"|"false")=>1,
        Some(Value::String(s)) if matches!(s.as_str(),"1"|"true")=>2,
        Some(Value::Number(n)) if n.as_u64()==Some(0)=>1,
        Some(Value::Number(n)) if n.as_u64()==Some(1)=>2,
        _=>0,
    }
}
fn queue_class(value:Option<&Value>)->usize{
    // The existing queue parser accepts up to 200 exact 11-byte IDs.
    // Observe shape without allocating a second Vec or retaining contents.
    match value{
        None=>32,Some(Value::Null)=>33,
        Some(Value::String(s)) if s.is_empty()=>34,
        Some(Value::Array(a)) if a.is_empty()=>34,
        Some(Value::String(s)) if s.len()<=2400=>{
            let mut n=0;
            if s.split(',').all(|id|{n+=1;n<=200&&video_id(id)}){35}else{36}
        }
        Some(Value::Array(a)) if a.len()<=200&&a.iter().all(|v|v.as_str().is_some_and(video_id))=>35,
        _=>36
    }
}
fn positive(value:&Value)->bool{matches!(value.as_i64(),Some(1|2))||matches!(value.as_str(),Some("1"|"2"))}
impl Diagnostics{
    fn bump(&mut self,i:usize){self.counts[i]=self.counts[i].saturating_add(1);self.dirty=true;}
    pub(super) fn observe(&mut self,name:&str,d:&Value){
        match name{
            "nowPlaying"|"onStateChange"=>{
                let now=name=="nowPlaying";
                self.bump(if now{0}else{1});let cpn=bounded_token(d.get("cpn"));self.bump(19+cpn);
                if cpn==1&&positive(&d["state"])&&id_class(d.get("videoId"))!=1{self.bump(22);}
                if now{
                    let list=list_class(d.get("listId"));self.bump(list);self.bump(queue_class(d.get("videoIds")));
                    if (8..=10).contains(&list)&&id_class(d.get("videoId"))==0&&d.get("state").is_none(){self.bump(11);}
                }
            }
            "playlistModified"|"onPlaylistModified"|"nowPlayingPlaylist"=>{
                self.bump(2);let list=list_class(d.get("listId"));let idx=index(d.get("currentIndex"));
                let first=id_class(d.get("firstVideoId"));self.bump(list);self.bump(idx);self.bump(15+first);
                self.bump(queue_class(d.get("videoIds")));
                if list==8&&idx==13&&first==1&&id_class(d.get("videoId"))==1{self.bump(18);}
            }
            "onPlaylistModeChanged"=>{
                self.bump(3);self.bump(26+flag_class(d.get("shuffleEnabled")));self.bump(29+flag_class(d.get("loopEnabled")));
            }
            "loungeStatus"=>{self.bump(4);self.bump(23+bounded_token(d.get("queueId")));}
            "autoplayUpNext"=>self.bump(37+id_class(d.get("videoId"))),
            _=>{}
        }
    }
    pub(super) fn matched_cpn(&mut self){self.bump(40);}
    pub(super) fn publish(&mut self,enabled:bool,context_ready:bool,s:&mut Value){
        const KEY:&str="title_queue_context_diagnostics";
        if !enabled{
            if let Some(o)=s.as_object_mut(){o.remove(KEY);}
            return;
        }
        let ready=if context_ready{1}else{0};
        if !self.dirty&&s[KEY]["private_pl_context_ready"].as_u64()==Some(ready){return;}
        let mut fields:serde_json::Map<String,Value>=KEYS.iter().zip(self.counts.iter()).map(|(key,count)|((*key).to_owned(),json!(count))).collect();
        fields.insert("private_pl_context_ready".into(),json!(ready));s[KEY]=Value::Object(fields);
        self.dirty=false;
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn context_shape_only_and_saturating_no_content_or_nonce(){
        let mut d=Diagnostics::default();let mut s=json!({});
        d.publish(false,false,&mut s);assert!(s.get("title_queue_context_diagnostics").is_none());
        d.observe("nowPlaying",&json!({"listId":"RQ_PRIVATE_QUEUE"}));
        d.observe("nowPlaying",&json!({"listId":"PL_PRIVATE_LIST","videoId":"abcdefghijk","cpn":"PRIVATE_NONCE","state":"1"}));
        d.observe("onStateChange",&json!({"cpn":"PRIVATE_NONCE","state":"1"}));
        d.observe("playlistModified",&json!({"listId":"PL_PRIVATE_LIST","currentIndex":"3","firstVideoId":"01234567890","videoId":"abcdefghijk","videoIds":["01234567890","abcdefghijk"]}));
        d.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":"false","loopEnabled":"true"}));
        d.observe("loungeStatus",&json!({"queueId":"PRIVATE_QUEUE_ID","devices":"PRIVATE_DEVICE"}));
        d.observe("autoplayUpNext",&json!({"videoId":"ABCDEFGHIJK"}));
        d.publish(true,false,&mut s);let v=&s["title_queue_context_diagnostics"];
        assert_eq!(v["now_playing"],2);assert_eq!(v["list_rq_like"],1);assert_eq!(v["list_pl_like"],2);
        assert_eq!(v["list_only_now_playing"],1);assert_eq!(v["positive_cpn_without_video_id"],1);
        assert_eq!(v["pl_index_first_shape"],1);assert_eq!(v["video_ids_omitted"],2);assert_eq!(v["video_ids_valid"],1);
        assert_eq!(v["shuffle_off"],1);assert_eq!(v["loop_on"],1);assert_eq!(v["queue_id_present"],1);assert_eq!(v["next_id_valid"],1);
        assert_eq!(v.as_object().unwrap().len(),KEYS.len()+1);assert!(v.as_object().unwrap().values().all(Value::is_u64));
        for forbidden in ["PRIVATE","abcdefghijk","01234567890","ABCDEFGHIJK"]{assert!(!v.to_string().contains(forbidden));}
        d.counts[0]=u32::MAX;d.observe("nowPlaying",&json!({"listId":42}));d.publish(true,false,&mut s);
        assert_eq!(s["title_queue_context_diagnostics"]["now_playing"],u32::MAX);
        assert_eq!(s["title_queue_context_diagnostics"]["list_invalid"],1);
        d.publish(false,false,&mut s);assert!(s.get("title_queue_context_diagnostics").is_none());
    }
    #[test]
    fn malformed_or_unverified_list_shape_never_implies_playlist_order(){
        let mut d=Diagnostics::default();let mut s=json!({});
        d.observe("playlistModified",&json!({"listId":"RQ_PRIVATE_QUEUE","currentIndex":3,"firstVideoId":"abcdefghijk","videoId":"01234567890","videoIds":null}));
        d.observe("playlistModified",&json!({"listId":"PL_PRIVATE_LIST","currentIndex":-1,"firstVideoId":"wrong","videoId":"01234567890","videoIds":["wrong"]}));
        d.observe("playlistModified",&json!({"listId":"OTHER_LIST","currentIndex":"1","firstVideoId":"abcdefghijk","videoId":"01234567890","videoIds":[]}));
        d.observe("onPlaylistModeChanged",&json!({"shuffleEnabled":"unknown"}));
        d.publish(true,false,&mut s);let v=&s["title_queue_context_diagnostics"];
        assert_eq!(v["pl_index_first_shape"],0);assert_eq!(v["video_ids_null"],1);assert_eq!(v["video_ids_invalid"],1);assert_eq!(v["video_ids_empty"],1);
        assert_eq!(v["index_invalid"],1);assert_eq!(v["first_video_invalid"],1);assert_eq!(v["shuffle_unknown"],1);
    }
}
