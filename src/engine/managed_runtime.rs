// SPDX-License-Identifier: GPL-3.0-or-later
//! Backend-owned, in-memory effective configuration. IPC admission is serialized.
use super::{runtime_snapshot as snapshot,Device,ipc_v1,profile_projection as projection};
use serde_json::{json,Value};
use std::{fs::{self,OpenOptions},io::Read,os::unix::fs::{MetadataExt,OpenOptionsExt},path::{Path,PathBuf}};
const FILE:&str="effective-runtime-v2.json";
const MARKER:&str="profiles-v1.seeded";
const OWNER:&[u8]=b"backend-runtime-v1\n";
pub(super) const CHANNEL:&str="_runtime_channel_whitelist";
pub(super) const VIDEO:&str="_runtime_video_whitelist";
#[derive(Clone,Copy,Debug,Eq,PartialEq)] pub(super) enum Error{Invalid,Unavailable,Conflict,Busy,Restart,Exhausted}
pub(super) struct Managed{dir:PathBuf,applied:snapshot::Snapshot}
fn absent(path:&Path)->Result<bool,Error>{match fs::symlink_metadata(path){Ok(_)=>Ok(false),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(true),Err(_)=>Err(Error::Unavailable)}}
fn private_read(dir:&Path,name:&str,limit:usize)->Result<Vec<u8>,Error>{
 let dm=fs::symlink_metadata(dir).map_err(|_|Error::Unavailable)?;let uid=unsafe{libc::geteuid()};
 if !dm.is_dir()||dm.uid()!=uid||dm.mode()&0o7777!=0o700{return Err(Error::Unavailable)}
 let f=OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK).open(dir.join(name)).map_err(|_|Error::Unavailable)?;
 let m=f.metadata().map_err(|_|Error::Unavailable)?;if !m.is_file()||m.uid()!=uid||m.mode()&0o7777!=0o600||m.nlink()!=1||m.len()>limit as u64{return Err(Error::Unavailable)}
 let mut bytes=Vec::new();f.take(limit as u64+1).read_to_end(&mut bytes).map_err(|_|Error::Unavailable)?;if bytes.len()>limit{return Err(Error::Invalid)}Ok(bytes)
}
fn load(dir:&Path)->Result<snapshot::Snapshot,Error>{if private_read(dir,MARKER,OWNER.len())?.as_slice()!=OWNER{return Err(Error::Invalid)}let b=private_read(dir,FILE,snapshot::LIMIT)?;snapshot::decode_with(&b,ipc_v1::parse).map_err(|_|Error::Invalid)}
fn rows(s:&snapshot::Snapshot)->&Vec<Value>{s.value()["devices"].as_array().unwrap()}
fn same_topology(a:&snapshot::Snapshot,b:&snapshot::Snapshot)->bool{let a=rows(a);let b=rows(b);a.len()==b.len()&&a.iter().zip(b).all(|(x,y)|["id","screen_id","offset_ms"].iter().all(|k|x[*k]==y[*k]))}
fn mapped(e:projection::ProjectionError)->Error{use projection::ProjectionError::*;match e{Busy=>Error::Busy,Conflict=>Error::Conflict,RevisionExhausted=>Error::Exhausted,_=>Error::Invalid}}
fn number(s:&Value,k:&str)->Result<u64,Error>{match s.get(k){None|Some(Value::Null)=>Ok(0),Some(v)=>v.as_u64().ok_or(Error::Invalid)}}
impl Managed{
 pub(super) fn open(dir:&Path,cfg:&mut Value)->Result<Option<Self>,Error>{
  if !absent(&dir.join("management-v2.transaction"))?{return Err(Error::Invalid)}
  if cfg.get("runtime_owner_schema").is_none(){
   if cfg.get("shared_profiles_schema").is_some()||!absent(&dir.join(MARKER))?||!absent(&dir.join("profiles-v1.json"))?||!absent(&dir.join(FILE))?||!absent(&dir.join("management-v2.json"))?||!absent(&dir.join("management-v2.view.json"))?||!absent(&dir.join("management-v2.backup"))?{return Err(Error::Invalid)}
   return Ok(None)
  }
  if cfg["runtime_owner_schema"].as_u64()!=Some(1)||cfg["shared_profiles_schema"].as_u64()!=Some(2){return Err(Error::Invalid)}
  let authority=fs::symlink_metadata(dir.join("management-v2.json")).map_err(|_|Error::Unavailable)?;if !authority.is_file()||authority.uid()!=unsafe{libc::geteuid()}||authority.mode()&0o7777!=0o600||authority.nlink()!=1{return Err(Error::Unavailable)}
  let applied=load(dir)?;let configured=cfg["devices"].as_array().ok_or(Error::Invalid)?;
  if configured.len()!=rows(&applied).len(){return Err(Error::Conflict)}
  let mut seen=std::collections::BTreeSet::new();
  for d in configured{let screen=d["screen_id"].as_str().ok_or(Error::Invalid)?;if !seen.insert(screen){return Err(Error::Conflict)}let row=rows(&applied).iter().find(|r|r["screen_id"]==screen).ok_or(Error::Conflict)?;let offset=match d.get("offset"){None=>0,Some(x)=>x.as_i64().ok_or(Error::Invalid)?};if offset!=row["offset_ms"].as_i64().unwrap(){return Err(Error::Conflict)}}
  drop(seen);
  for field in ["channel_whitelist","video_whitelist"]{cfg[field]=json!(applied.value()[field].as_array().unwrap().iter().map(|x|json!({"id":x})).collect::<Vec<_>>());}
  Ok(Some(Self{dir:dir.to_owned(),applied}))
 }
 pub(super) fn status(&self)->Value{json!({"mode":"backend","schema":2,"revision":self.applied.revision().to_string(),"digest":self.applied.digest()})}
 pub(super) fn policy(&self,id:&str)->Result<Value,Error>{let row=rows(&self.applied).iter().find(|r|r["id"]==id).ok_or(Error::Conflict)?;let mut p=snapshot::with_mirrors(&row["policy"]).ok_or(Error::Invalid)?;p["statistics"]=json!(if row["statistics"]==true{"1"}else{"0"});Ok(p)}
 pub(super) fn initialize_state(&self,state:&mut Value){state[CHANNEL]=self.applied.value()["channel_whitelist"].clone();state[VIDEO]=self.applied.value()["video_whitelist"].clone();state["_runtime_segment_seek_busy"]=json!(false);}
 pub(super) fn apply(&mut self,devices:&[Device],expected:&str,expected_digest:&str,revision:&str,digest:&str)->Result<Value,Error>{
  let valid_rev=|s:&str|s.parse::<u64>().ok().filter(|n|*n>0&&n.to_string()==s).is_some();let valid_hash=|s:&str|s.len()==64&&s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b));
  if !valid_rev(expected)||!valid_rev(revision)||!valid_hash(expected_digest)||!valid_hash(digest){return Err(Error::Invalid)}
  let current=self.applied.revision().to_string();
  if revision==current&&digest==self.applied.digest(){let mut r=self.status();r["status"]=json!("unchanged");return Ok(r)}
  if expected!=current||expected_digest!=self.applied.digest(){return Err(Error::Conflict)}
  let next=load(&self.dir)?;
  if next.revision().to_string()!=revision||next.digest()!=digest||self.applied.revision().checked_add(1)!=Some(next.revision())||next.value()["previous_digest"].as_str()!=Some(expected_digest){return Err(Error::Conflict)}
  if !same_topology(&self.applied,&next){return Err(Error::Restart)}
  let lists_changed=["channel_whitelist","video_whitelist"].iter().any(|k|next.value()[*k]!=self.applied.value()[*k]);
  if devices.len()!=rows(&next).len(){return Err(Error::Conflict)}
  let mut ordered=Vec::with_capacity(devices.len());for d in devices{let s=d.state.lock().map_err(|_|Error::Unavailable)?;ordered.push((s["id"].as_str().ok_or(Error::Invalid)?.to_owned(),d));}
  ordered.sort_by(|a,b|a.0.cmp(&b.0));if ordered.iter().zip(rows(&next)).any(|((id,_),r)|r["id"].as_str()!=Some(id.as_str())){return Err(Error::Conflict)}
  let mut locked=Vec::with_capacity(ordered.len());for (_,d) in &ordered{locked.push(d.state.lock().map_err(|_|Error::Unavailable)?)}
  let mut staged=Vec::with_capacity(locked.len());
  for ((s,old),row) in locked.iter().zip(rows(&self.applied)).zip(rows(&next)){
   if s["id"]!=row["id"]||s[CHANNEL]!=self.applied.value()["channel_whitelist"]||s[VIDEO]!=self.applied.value()["video_whitelist"]{return Err(Error::Conflict)}
   let old_p=snapshot::with_mirrors(&old["policy"]).ok_or(Error::Invalid)?;
   let old_stats=if old["statistics"]==true{"1"}else{"0"};
   if old_p.as_object().unwrap().iter().any(|(k,v)|s["policy_overrides"][k]!=*v)||s["policy_overrides"]["statistics"]!=old_stats{return Err(Error::Conflict)}
   // Schema-2 schedule bytes remain authenticated for compatibility only.
   // They neither alter the live policy nor fence an unrelated active command.
   if lists_changed&&(!matches!(s.get("auto_seek_pending"),None|Some(Value::Null)|Some(Value::Bool(false)))||s["_runtime_segment_seek_busy"].as_bool()!=Some(false)){return Err(Error::Busy)}
   let rev=number(s,"_settings_revision")?;
   let mut stage=projection::stage_projection(s,Some(projection::Desired{behavior:&row["policy"],statistics:row["statistics"]==true,expected_settings_revision:rev}),&snapshot::with_mirrors).map_err(mapped)?;
   if lists_changed{
    if !stage.changed{stage.next["_settings_revision"]=json!(rev.checked_add(1).ok_or(Error::Exhausted)?);}stage.next[CHANNEL]=next.value()["channel_whitelist"].clone();stage.next[VIDEO]=next.value()["video_whitelist"].clone();stage.changed=true;
   }
   if stage.segment_changed||lists_changed{number(s,"_segment_policy_epoch")?.checked_add(1).ok_or(Error::Exhausted)?;stage.segment_changed=true;}
   if let Some(o)=stage.next.as_object_mut(){o.remove("_settings_undo");o.remove("_profile_custom_undo");}staged.push(stage);
  }
  for (s,stage) in locked.iter_mut().zip(staged){if stage.changed{**s=stage.next;}if stage.segment_changed{super::invalidate_segment_policy(s,super::segment_modes::KEY);}}
  self.applied=next;let mut r=self.status();r["status"]=json!("applied");Ok(r)
 }
}

#[cfg(test)] mod tests{
 use super::*;use std::{io::Write,os::unix::fs::DirBuilderExt,sync::{Arc,Mutex,mpsc}};
 struct Temp(PathBuf);impl Drop for Temp{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
 fn temp()->Temp{let mut salt=[0u8;8];openssl::rand::rand_bytes(&mut salt).unwrap();let p=std::env::temp_dir().join(format!("managed-runtime-{}-{}",std::process::id(),u64::from_le_bytes(salt)));fs::DirBuilder::new().mode(0o700).create(&p).unwrap();Temp(p)}
 fn file(dir:&Path,name:&str,b:&[u8]){let path=dir.join(name);let tmp=dir.join(format!("{name}.new"));let mut f=OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).unwrap();f.write_all(b).unwrap();f.sync_all().unwrap();fs::rename(tmp,path).unwrap();}
 fn sample()->Value{let screen="FixtureScreen_123";let p=json!({"controller_mode":"cooperative","minimum_skip_length":"1","segment_category_modes":super::super::segment_modes::Plan::legacy("sponsor").unwrap().encode(),"auto_play":"1","skip_ads":"1","skip_sponsorblock":"1","auto_mute_mode":"normal","early_audio_restore":"0"});json!({"schema":2,"revision":"1","previous_digest":null,"digest":"0".repeat(64),"devices":[{"id":"2d2c642191b0819b87bf7bf26f3fecfe","screen_id":screen,"offset_ms":-12,"policy":p,"statistics":true,"schedule":{"enabled":false,"windows":[]}}],"channel_whitelist":[],"video_whitelist":[]})}
 fn seal(mut v:Value)->Value{let digest=snapshot::calculated(&v).unwrap();v["digest"]=json!(digest);v}
 fn config()->Value{json!({"runtime_owner_schema":1,"shared_profiles_schema":2,"devices":[{"screen_id":"FixtureScreen_123","offset":-12}]})}
 #[test] fn orphan_backend_management_evidence_blocks_standalone(){
  for name in ["management-v2.view.json","management-v2.backup"]{
   let t=temp();file(&t.0,name,b"{}");assert!(matches!(Managed::open(&t.0,&mut json!({"devices":[]})),Err(Error::Invalid)));
   assert_eq!(fs::read(t.0.join(name)).unwrap(),b"{}");
  }
 }
 #[test] fn owner_mode_fail_closed(){let t=temp();let dir=&t.0;assert!(Managed::open(dir,&mut json!({"devices":[]})).unwrap().is_none());file(dir,"management-v2.transaction",b"{}");assert!(matches!(Managed::open(dir,&mut json!({"devices":[]})),Err(Error::Invalid)));fs::remove_file(dir.join("management-v2.transaction")).unwrap();let v=seal(sample());file(dir,FILE,v.to_string().as_bytes());assert!(matches!(Managed::open(dir,&mut config()),Err(Error::Unavailable)));file(dir,"management-v2.json",b"{}");file(dir,MARKER,b"profiles-v1\n");assert!(matches!(Managed::open(dir,&mut config()),Err(Error::Invalid)));assert!(matches!(Managed::open(dir,&mut json!({"devices":[]})),Err(Error::Invalid)));file(dir,MARKER,OWNER);let mut cfg=config();cfg["shared_profiles_schema"]=json!(1);assert!(matches!(Managed::open(dir,&mut cfg),Err(Error::Invalid)));let m=Managed::open(dir,&mut config()).unwrap().unwrap();assert_eq!(m.status()["revision"],"1");}
 #[test] fn authenticated_legacy_schedule_is_inert_and_schedule_only_cas_is_not_busy(){
  let t=temp();let dir=&t.0;let mut old=sample();old["devices"][0]["schedule"]=json!({"enabled":true,"windows":[{"days":127,"start":60,"end":120}]});let old=seal(old);
  file(dir,"management-v2.json",b"{}");file(dir,MARKER,OWNER);file(dir,FILE,old.to_string().as_bytes());
  let mut m=Managed::open(dir,&mut config()).unwrap().unwrap();let id="2d2c642191b0819b87bf7bf26f3fecfe";
  let policy=m.policy(id).unwrap();assert!(policy.get("automation_schedule").is_none());
  let mut state=json!({"id":id,"connection":"connected","_settings_audio_busy":true,"command_pending":true,"ad_active":true,"auto_seek_pending":true,"policy_overrides":policy,"_settings_revision":7,"_segment_policy_epoch":2});
  m.initialize_state(&mut state);state["_runtime_segment_seek_busy"]=json!(true);
  let (tx,_rx)=mpsc::sync_channel(1);let devices=[Device{state:Arc::new(Mutex::new(state.clone())),tx,policy:dir.join("never-write.json")}];
  let mut next=old.clone();next["revision"]=json!("2");next["previous_digest"]=old["digest"].clone();next["devices"][0]["schedule"]=json!({"enabled":false,"windows":[]});let next=seal(next);
  file(dir,FILE,next.to_string().as_bytes());
  assert_eq!(m.apply(&devices,"1",old["digest"].as_str().unwrap(),"2",next["digest"].as_str().unwrap()).unwrap()["status"],"applied");
  assert_eq!(*devices[0].state.lock().unwrap(),state);assert_eq!(m.status()["revision"],"2");
 }
 #[test] fn cas_whitelist_in_memory_and_no_partial_busy(){let t=temp();let dir=&t.0;let old=seal(sample());file(dir,"management-v2.json",b"{}");file(dir,MARKER,OWNER);file(dir,FILE,old.to_string().as_bytes());let mut m=Managed::open(dir,&mut config()).unwrap().unwrap();let id="2d2c642191b0819b87bf7bf26f3fecfe";let mut state=json!({"id":id,"connection":"disconnected","_settings_audio_busy":false,"auto_seek_pending":false,"policy_overrides":m.policy(id).unwrap(),"lifetime_stats":{"ad_mutes":9},"segments":[{"start":1,"end":2}],"_segment_policy_epoch":0});m.initialize_state(&mut state);let (tx,_rx)=mpsc::sync_channel(1);let d=Device{state:Arc::new(Mutex::new(state)),tx,policy:dir.join("never-write.json")};let devices=[d];let mut next=old.clone();next["revision"]=json!("2");next["previous_digest"]=old["digest"].clone();next["video_whitelist"]=json!(["aaaaaaaaaaa"]);let next=seal(next);file(dir,FILE,next.to_string().as_bytes());let oldh=old["digest"].as_str().unwrap();let newh=next["digest"].as_str().unwrap();assert_eq!(m.apply(&devices,"1",&"0".repeat(64),"2",newh),Err(Error::Conflict));devices[0].state.lock().unwrap()["_runtime_segment_seek_busy"]=json!(true);let before=devices[0].state.lock().unwrap().clone();assert_eq!(m.apply(&devices,"1",oldh,"2",newh),Err(Error::Busy));assert_eq!(*devices[0].state.lock().unwrap(),before);assert_eq!(m.status()["revision"],"1");devices[0].state.lock().unwrap()["_runtime_segment_seek_busy"]=json!(false);let r=m.apply(&devices,"1",oldh,"2",newh).unwrap();assert_eq!(r["status"],"applied");let s=devices[0].state.lock().unwrap();assert_eq!(s[VIDEO],json!(["aaaaaaaaaaa"]));assert_eq!(s["_segment_policy_epoch"],1);assert_eq!(s["segments"],json!([]));assert_eq!(s["lifetime_stats"]["ad_mutes"],9);drop(s);assert!(!dir.join("never-write.json").exists());assert_eq!(m.apply(&devices,"1",oldh,"2",newh).unwrap()["status"],"unchanged");}
}
