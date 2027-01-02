// SPDX-License-Identifier: GPL-3.0-or-later
//! Private portable effective runtime snapshot, schema 2. Validation only.
//! Callers must supply a recursive duplicate-rejecting JSON parser. No I/O,
//! application configuration CRUD, mutation, or live worker admission here.
use serde_json::{json,Value};
use std::fmt::Write;
use super::segment_modes::Plan;
pub(super) const LIMIT:usize=262_144;
const POLICY:[&str;8]=["controller_mode","minimum_skip_length","segment_category_modes","auto_play","skip_ads","skip_sponsorblock","auto_mute_mode","early_audio_restore"];
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub(super) enum Error { Size, Json, Schema, Revision, Previous, Digest, Devices, Identity, Offset, Policy, Statistics, Schedule, Whitelist, VideoWhitelist }
pub(super) struct Snapshot(Value);
impl Snapshot {
    pub(super) fn value(&self)->&Value {&self.0}
    pub(super) fn revision(&self)->u64 {self.0["revision"].as_str().unwrap().parse().unwrap()}
    pub(super) fn digest(&self)->&str {self.0["digest"].as_str().unwrap()}
}
fn exact(v:&Value,keys:&[&str])->bool {v.as_object().is_some_and(|o|o.len()==keys.len()&&keys.iter().all(|k|o.contains_key(*k)))}
fn hex(s:&str,n:usize)->bool {s.len()==n&&s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
fn text(v:&Value)->Option<&str>{v.as_str()}
fn id_chars(s:&str)->bool{s.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'||b==b'-')}
fn hex_bytes(bytes:&[u8])->String{bytes.iter().map(|b|format!("{b:02x}")).collect()}
fn ordinal(s:&str)->Option<u64>{let n=s.parse::<u64>().ok()?;(n>0&&n.to_string()==s).then_some(n)}
fn bit(v:&Value)->Option<&'static str>{v.as_bool().map(|b|if b{"1"}else{"0"})}
fn canonical_policy(p:&Value)->bool{
    if !exact(p,&POLICY){return false;}
    let Some(mode)=p["controller_mode"].as_str()else{return false};
    let Some(mute)=p["auto_mute_mode"].as_str()else{return false};
    let Some(minimum)=p["minimum_skip_length"].as_str()else{return false};
    let Some(n)=minimum.parse::<u32>().ok()else{return false};
    let Some(raw)=p["segment_category_modes"].as_str()else{return false};
    matches!(mode,"standard"|"passive"|"cooperative")&&matches!(mute,"off"|"normal"|"aggressive")&&n<=604800&&n.to_string()==minimum&&Plan::parse(raw).is_some_and(|x|x.encode()==raw)&&["auto_play","skip_ads","skip_sponsorblock","early_audio_restore"].iter().all(|k|matches!(p[*k].as_str(),Some("0"|"1")))
}
pub(super) fn with_mirrors(p:&Value)->Option<Value>{if !canonical_policy(p){return None}let mut out=p.clone();out["mute_ads"]=json!(if p["auto_mute_mode"]=="normal"{"1"}else{"0"});Plan::parse(p["segment_category_modes"].as_str()?)?.write(&mut out);Some(out)}
fn lines(v:&Value)->Result<String,Error>{
    if !exact(v,&["schema","revision","previous_digest","digest","devices","channel_whitelist","video_whitelist"])||v["schema"].as_u64()!=Some(2){return Err(Error::Schema)}
    let raw=v["revision"].as_str().ok_or(Error::Revision)?;
    let rev=ordinal(raw).ok_or(Error::Revision)?;
    let previous=match (&v["previous_digest"],rev){(Value::Null,1)=>"-",(Value::String(s),n) if n>1&&hex(s,64)=>s.as_str(),_=>return Err(Error::Previous)};
    if !v["digest"].as_str().is_some_and(|s|hex(s,64)){return Err(Error::Digest)}
    let devices=v["devices"].as_array().filter(|x|x.len()<=64).ok_or(Error::Devices)?;
    let mut out=format!("sbtv-effective-runtime-v2\nrevision={raw}\nprevious={previous}\ndevices={}\n",devices.len());
    let mut prior:Option<&str>=None;
    for d in devices{
        if !exact(d,&["id","screen_id","offset_ms","policy","statistics","schedule"]){return Err(Error::Devices)}
        let id=d["id"].as_str().filter(|x|hex(x,32)).ok_or(Error::Identity)?;
        let screen=d["screen_id"].as_str().filter(|x|(8..=128).contains(&x.len())&&id_chars(x)).ok_or(Error::Identity)?;
        let md5=openssl::hash::hash(openssl::hash::MessageDigest::md5(),screen.as_bytes()).map_err(|_|Error::Identity)?;
        if hex_bytes(md5.as_ref())!=id||prior.is_some_and(|p|p>=id){return Err(Error::Identity)}
        prior=Some(id);
        let offset=d["offset_ms"].as_i64().filter(|n|(-10000..=10000).contains(n)).ok_or(Error::Offset)?;
        let p=&d["policy"];if !canonical_policy(p){return Err(Error::Policy)}
        let stats=bit(&d["statistics"]).ok_or(Error::Statistics)?;
        // Legacy field retained ONLY in the schema-2 authenticated wire digest.
        // Managed runtime never projects it into live policy or automation.
        let s=&d["schedule"];if !exact(s,&["enabled","windows"]){return Err(Error::Schedule)}
        let enabled=bit(&s["enabled"]).ok_or(Error::Schedule)?;
        let windows=s["windows"].as_array().filter(|a|a.len()<=16&&(enabled=="0"||!a.is_empty())).ok_or(Error::Schedule)?;
        write!(&mut out,"device={id}|{screen}|{offset}").unwrap();
        for k in POLICY{write!(&mut out,"|{}",text(&p[k]).unwrap()).unwrap();}
        writeln!(&mut out,"|{stats}|{enabled}|{}",windows.len()).unwrap();
        let mut previous_window=None;
        for w in windows{
            if !exact(w,&["days","start","end"]){return Err(Error::Schedule)}
            let days=w["days"].as_u64().filter(|n|(1..=127).contains(n)).ok_or(Error::Schedule)?;
            let start=w["start"].as_u64().filter(|n|*n<1440).ok_or(Error::Schedule)?;
            let end=w["end"].as_u64().filter(|n|*n<1440).ok_or(Error::Schedule)?;
            let tuple=(days,start,end);
            if start==end||previous_window.is_some_and(|p|p>=tuple){return Err(Error::Schedule)}
            previous_window=Some(tuple);
            writeln!(&mut out,"window={days}|{start}|{end}").unwrap();
        }
    }
    let whitelist=v["channel_whitelist"].as_array().filter(|a|a.len()<=1024).ok_or(Error::Whitelist)?;
    writeln!(&mut out,"whitelist={}",whitelist.len()).unwrap();
    let mut previous=None;
    for ch in whitelist{
        let id=ch.as_str().filter(|s|s.len()==24&&s.starts_with("UC")&&id_chars(s)).ok_or(Error::Whitelist)?;
        if previous.is_some_and(|p|p>=id){return Err(Error::Whitelist)}
        previous=Some(id);writeln!(&mut out,"channel={id}").unwrap();
    }
    let videos=v["video_whitelist"].as_array().filter(|a|a.len()<=1024-whitelist.len()).ok_or(Error::VideoWhitelist)?;
    writeln!(&mut out,"videos={}",videos.len()).unwrap();let mut previous=None;
    for row in videos{
        let id=row.as_str().filter(|s|s.len()==11&&id_chars(s)).ok_or(Error::VideoWhitelist)?;
        if previous.is_some_and(|p|p>=id){return Err(Error::VideoWhitelist)}
        previous=Some(id);writeln!(&mut out,"video={id}").unwrap();
    }
    Ok(out)
}
pub(super) fn calculated(v:&Value)->Result<String,Error>{Ok(hex_bytes(&openssl::sha::sha256(lines(v)?.as_bytes())))}
pub(super) fn decode_with<E>(bytes:&[u8],parse:impl FnOnce(&[u8])->Result<Value,E>)->Result<Snapshot,Error>{
    if bytes.is_empty()||bytes.len()>LIMIT{return Err(Error::Size)}
    let v=parse(bytes).map_err(|_|Error::Json)?;
    if Some(calculated(&v)?.as_str())!=v["digest"].as_str(){return Err(Error::Digest)}
    Ok(Snapshot(v))
}
#[cfg(test)] mod tests {
use super::*; use serde_json::json;
fn fixture()->Value{json!({"schema":2,"revision":"1","previous_digest":null,"digest":"b98e200d47d3f5d676c3795aaeef3fc9fb36a3d8d6068a8b0c6da92ba5845011","devices":[{"id":"2d2c642191b0819b87bf7bf26f3fecfe","screen_id":"FixtureScreen_123","offset_ms":-12,"policy":{"controller_mode":"cooperative","minimum_skip_length":"1","segment_category_modes":"sponsor:auto,selfpromo:ignore,intro:ignore,outro:ignore,music_offtopic:ignore,interaction:ignore,exclusive_access:ignore,preview:ignore,filler:ignore,hook:ignore","auto_play":"1","skip_ads":"1","skip_sponsorblock":"1","auto_mute_mode":"normal","early_audio_restore":"0"},"statistics":true,"schedule":{"enabled":true,"windows":[{"days":127,"start":60,"end":120}]}}],"channel_whitelist":["UCAAAAAAAAAAAAAAAAAAAAAA"],"video_whitelist":[]})}
fn decode(v:&Value)->Result<Snapshot,Error>{decode_with(v.to_string().as_bytes(),super::super::ipc_v1::parse)}
#[test] fn cross_language_vector_and_tamper(){let mut v=fixture();assert_eq!(calculated(&v).unwrap(),v["digest"].as_str().unwrap());let s=decode(&v).unwrap();assert_eq!(s.revision(),1);assert_eq!(s.digest(),v["digest"].as_str().unwrap());assert_eq!(s.value(),&v);v["devices"][0]["statistics"]=json!(false);assert!(matches!(decode(&v),Err(Error::Digest)));}
#[test] fn strict_fields_and_chain_shape(){let mut v=fixture();v["profile_id"]=json!("x");assert!(matches!(decode(&v),Err(Error::Schema)));let mut v=fixture();v["revision"]=json!("01");assert!(matches!(decode(&v),Err(Error::Revision)));let mut v=fixture();v["revision"]=json!("2");assert!(matches!(decode(&v),Err(Error::Previous)));let mut v=fixture();v["revision"]=json!("2");v["previous_digest"]=json!(fixture()["digest"]);let digest=calculated(&v).unwrap();v["digest"]=json!(digest);assert_eq!(decode(&v).unwrap().revision(),2);let bytes=br#"{"schema":1,"schema":1}"#;assert!(matches!(decode_with(bytes,super::super::ipc_v1::parse),Err(Error::Json)));}
#[test] fn bounds_and_canonical_structure(){for (field,bad,want) in [("id",json!("00000000000000000000000000000000"),Error::Identity),("offset_ms",json!(10001),Error::Offset),("statistics",json!("1"),Error::Statistics),("schedule",json!({"enabled":true,"windows":[]}),Error::Schedule)]{let mut v=fixture();v["devices"][0][field]=bad;assert!(matches!(decode(&v),Err(e) if e==want));}let mut v=fixture();v["devices"][0]["policy"]["minimum_skip_length"]=json!("01");assert!(matches!(decode(&v),Err(Error::Policy)));let mut v=fixture();let row=v["devices"][0].clone();v["devices"].as_array_mut().unwrap().push(row);assert!(matches!(decode(&v),Err(Error::Identity)));let mut v=fixture();let ch=v["channel_whitelist"][0].clone();v["channel_whitelist"].as_array_mut().unwrap().push(ch);assert!(matches!(decode(&v),Err(Error::Whitelist)));let mut v=fixture();v["video_whitelist"]=json!(["not-valid"]);assert!(matches!(decode(&v),Err(Error::VideoWhitelist)));let mut v=fixture();v["video_whitelist"]=json!(["aaaaaaaaaaa","aaaaaaaaaaa"]);assert!(matches!(decode(&v),Err(Error::VideoWhitelist)));let oversize=vec![b' ';LIMIT+1];assert!(matches!(decode_with(&oversize,super::super::ipc_v1::parse),Err(Error::Size)));}
}
