// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit Linux standalone entry points; legacy Backend invocation is unchanged.
use super::{Result,ipc_v1,managed_runtime,md5};
use serde_json::{json,Value};
use std::{env,fs,io::{Read,Write},os::{fd::AsRawFd,unix::fs::{DirBuilderExt,MetadataExt,OpenOptionsExt}},path::{Path,PathBuf}};
const LIMIT:u64=262144;
pub(super) const HELP:&str="sponsorblocktv-engine (Linux)\n  init --data-dir PATH | --default
  check-config --data-dir PATH | --default
  run --data-dir PATH [--socket PATH] | --default [--socket PATH]
  core-info | --version | --help
  DATA_DIR (legacy Backend launch; SBTV_SOCKET)
";
const EXAMPLE:&str=include_str!("../../examples/standalone-config.json");
fn uid()->u32{unsafe{libc::geteuid()}}
fn absolute(p:PathBuf)->Result<PathBuf>{if !p.is_absolute(){return Err("absolute path required".into())}Ok(p)}
fn default_dir()->Result<PathBuf>{
    if uid()==0{return Err("root requires explicit --data-dir".into())}
    let base=if let Some(p)=env::var_os("XDG_DATA_HOME"){absolute(p.into())?}
        else{absolute(PathBuf::from(env::var_os("HOME").ok_or("HOME unavailable")?))?.join(".local/share")};
    Ok(base.join("sponsorblocktv"))
}
fn trusted(path:&Path)->Result<PathBuf>{
    let canonical=path.canonicalize()?;
    if path!=canonical{return Err("use canonical path without symlink ancestors".into())}
    for p in canonical.ancestors(){
        let m=fs::symlink_metadata(p)?;
        if !m.is_dir()||!(m.uid()==0||m.uid()==uid())||(m.mode()&0o022!=0&&m.mode()&0o1000==0){return Err("untrusted directory ancestor".into())}
    }
    Ok(canonical)
}
fn private_directory(dir:&Path)->Result<()>{
    trusted(dir)?;
    let m=fs::symlink_metadata(dir)?;
    if !m.is_dir()||m.uid()!=uid()||m.mode()&0o7777!=0o700{return Err("data directory must be owned, non-symlink, mode 0700".into())}
    Ok(())
}
fn private_file(path:&Path,limit:u64)->Result<Vec<u8>>{
    let f=fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK).open(path)?;
    let m=f.metadata()?;
    if !m.is_file()||m.uid()!=uid()||m.mode()&0o7777!=0o600||m.nlink()!=1||m.len()>limit{return Err("unsafe or oversized standalone file".into())}
    let mut bytes=Vec::new();f.take(limit+1).read_to_end(&mut bytes)?;
    if bytes.len() as u64>limit{return Err("oversized standalone file".into())}Ok(bytes)
}
fn init(dir:&Path)->Result<()>{
    // No recursive creation, no adoption or cleanup of existing directories.
    let parent=dir.parent().ok_or("data directory parent")?;
    let canonical=trusted(parent)?;
    let path=canonical.join(dir.file_name().ok_or("data directory name")?);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    private_directory(&path)?;
    let mut f=fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW|libc::O_CLOEXEC).open(path.join("config.json"))?;
    f.write_all(EXAMPLE.as_bytes())?;f.sync_all()?;fs::File::open(path)?.sync_all()?;Ok(())
}
fn valid_screen(s:&str)->bool{(8..=128).contains(&s.len())&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))}
fn strict_policy(v:&Value)->Result<()>{
    if !v.is_object(){return Err("policy must be an object".into())}
    for k in ["controller_mode","minimum_skip_length","skip_categories","statistics","auto_play","mute_ads","skip_ads","skip_sponsorblock","early_audio_restore","auto_mute_mode",super::segment_modes::KEY]{
        let Some(value)=v.get(k)else{continue};
        if k==super::segment_modes::KEY&&value=="inherit"{continue}
        let val=match value{
            Value::String(s)=>s.clone(),
            Value::Bool(b) if matches!(k,"statistics"|"auto_play"|"mute_ads"|"skip_ads"|"skip_sponsorblock"|"early_audio_restore")=>u8::from(*b).to_string(),
            Value::Number(n) if k=="minimum_skip_length"||matches!(k,"statistics"|"auto_play"|"mute_ads"|"skip_ads"|"skip_sponsorblock"|"early_audio_restore")=>n.to_string(),
            Value::Array(a) if k=="skip_categories"=>{
                if a.is_empty(){"none".into()}else{
                    let mut seen=std::collections::BTreeSet::new();let mut cats=Vec::new();
                    for c in a{let c=c.as_str().ok_or("invalid category")?;if !seen.insert(c){return Err("duplicate category".into())}cats.push(c)}
                    cats.join(",")
                }
            },
            _=>return Err(format!("invalid standalone policy field: {k}").into())
        };
        if !super::valid(k,&val){return Err(format!("invalid standalone policy field: {k}").into())}
    }
    Ok(())
}
fn lock(dir:&Path)->Result<fs::File>{
    private_directory(dir)?;
    let f=fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY|libc::O_NOFOLLOW|libc::O_CLOEXEC).open(dir)?;
    if unsafe{libc::flock(f.as_raw_fd(),libc::LOCK_EX|libc::LOCK_NB)}!=0{return Err("standalone data directory already in use".into())}
    Ok(f)
}
fn socket_path(path:PathBuf)->Result<PathBuf>{
    let path=absolute(path)?;
    let folder=path.parent().ok_or("socket folder")?;
    let parent=folder.parent().ok_or("socket ancestor")?;
    trusted(parent)?;
    match fs::symlink_metadata(folder){
        Ok(_)=>private_directory(folder)?,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        Err(e)=>return Err(e.into())
    }
    Ok(path)
}
pub(super) fn check(dir:&Path)->Result<Value>{
    private_directory(dir)?;
    let mut cfg=ipc_v1::parse(&private_file(&dir.join("config.json"),LIMIT)?)?;
    if cfg.get("runtime_owner_schema").is_some(){return Err("Backend-managed directory: use Backend".into())}
    if managed_runtime::Managed::open(dir,&mut cfg).map_err(|_|"managed or invalid directory")?.is_some(){return Err("Backend-managed directory".into())}
    strict_policy(&cfg)?;
    super::resolve_policy(&cfg,&json!({}),&json!({}))?;
    let devices=cfg["devices"].as_array().ok_or("devices must be an array")?;
    if devices.len()>64{return Err("too many devices".into())}
    let mut seen=std::collections::BTreeSet::new();
    for d in devices{
        let screen=d["screen_id"].as_str().filter(|s|valid_screen(s)).ok_or("invalid screen ID")?;
        if !seen.insert(screen){return Err("duplicate screen ID".into())}
        if d.get("offset").is_some_and(|v|v.as_i64().is_none()){return Err("offset must be integer milliseconds".into())}
        let p=dir.join(format!("tv-policy-{}.json",md5(screen)));
        let saved=match fs::symlink_metadata(&p){
            Ok(_)=>ipc_v1::parse(&private_file(&p,LIMIT)?)?,
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>json!({}),
            Err(e)=>return Err(e.into())
        };
        strict_policy(d)?;strict_policy(&saved)?;super::resolve_policy(&cfg,d,&saved)?;
    }
    super::player::validate_standalone_whitelist(&cfg)?;
    let seed=dir.join("controller-id");
    match fs::symlink_metadata(&seed){
        Ok(_)=>{let b=private_file(&seed,32)?;if b.len()!=32||!b.iter().all(|b|b.is_ascii_hexdigit()){return Err("invalid controller seed".into())}}
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        Err(e)=>return Err(e.into())
    }
    Ok(cfg)
}
pub(super) enum Action{Legacy,Done,Run(PathBuf,PathBuf,Value,fs::File)}
pub(super) fn dispatch(args:&[String])->Result<Action>{
    let Some(cmd)=args.first().map(String::as_str)else{return Ok(Action::Legacy)};
    if args.len()==1&&matches!(cmd,"--help"|"-h"){print!("{HELP}");return Ok(Action::Done)}
    if args.len()==1&&cmd=="--version"{println!("{}",rustwrt_cast_core::identity::engine_info());return Ok(Action::Done)}
    if !matches!(cmd,"init"|"check-config"|"run")||args.len()==1{return Ok(Action::Legacy)}
    let mut dir=None;let mut sock=None;let mut i=1;
    while i<args.len(){match args[i].as_str(){
        "--default" if dir.is_none()=>{dir=Some(default_dir()?);i+=1;}
        "--data-dir" if dir.is_none()=>{dir=Some(absolute(PathBuf::from(args.get(i+1).ok_or("missing data directory")?))?);i+=2;}
        "--socket" if cmd=="run"&&sock.is_none()=>{sock=Some(absolute(PathBuf::from(args.get(i+1).ok_or("missing socket path")?))?);i+=2;}
        _=>return Err("invalid standalone options; see --help".into())
    }}
    let dir=dir.ok_or("use --data-dir or --default")?;
    match cmd{
        "init"=>{init(&dir)?;println!("{}",json!({"ok":true,"initialized":true}));Ok(Action::Done)}
        "check-config"=>{let cfg=check(&dir)?;println!("{}",json!({"ok":true,"devices":cfg["devices"].as_array().unwrap().len()}));Ok(Action::Done)}
        _=>{let owner=lock(&dir)?;let cfg=check(&dir)?;let socket=sock.or_else(||env::var_os("SBTV_SOCKET").map(PathBuf::from)).unwrap_or_else(||dir.join("run/engine.sock"));Ok(Action::Run(dir,socket_path(socket)?,cfg,owner))}
    }
}
#[cfg(test)]mod tests{
 use super::*;
 #[test]fn init_private_and_no_overwrite()->Result<()>{
  let dir=env::temp_dir().canonicalize()?.join(format!("sbtv-init-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
  init(&dir)?;assert!(check(&dir)?["devices"].as_array().unwrap().is_empty());assert!(init(&dir).is_err());
  assert_eq!(fs::read(dir.join("config.json"))?,EXAMPLE.as_bytes());
  fs::write(dir.join("management-v2.json"),b"{}")?;assert!(check(&dir).is_err());fs::remove_dir_all(dir)?;Ok(())
 }
 #[test]fn strict_policy_and_whitelist_invalid(){
  for v in [json!({"controller_mode":"wrong"}),json!({"skip_ads":12}),json!({"minimum_skip_length":1.2}),json!({"skip_categories":["sponsor",1]})]{assert!(strict_policy(&v).is_err())}
  assert!(strict_policy(&json!({"skip_ads":true,"minimum_skip_length":12})).is_ok());
  assert!(super::super::player::validate_standalone_whitelist(&json!({"video_whitelist":["abcdefghijk","abcdefghijk"]})).is_err());
  assert!(super::super::player::validate_standalone_whitelist(&json!({"channel_whitelist":[{"id":"UCabcdefghijklmnopqrstuv"},{"id":"UCabcdefghijklmnopqrstuv"}]})).is_err());
 }
 #[test]fn directory_lock_and_symlink_refusal()->Result<()>{
  let dir=env::temp_dir().canonicalize()?.join(format!("sbtv-lock-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
  init(&dir)?;let first=lock(&dir)?;assert!(lock(&dir).is_err());drop(first);assert!(lock(&dir).is_ok());
  let alias=dir.with_extension("alias");std::os::unix::fs::symlink(&dir,&alias)?;
  assert!(check(&alias).is_err());assert!(socket_path(alias.join("run/engine.sock")).is_err());fs::remove_file(alias)?;
  fs::remove_dir_all(dir)?;Ok(())
 }
 #[test]fn legacy_positional_is_preserved()->Result<()>{assert!(matches!(dispatch(&["run".into()])?,Action::Legacy));assert!(matches!(dispatch(&["/tmp/data".into()])?,Action::Legacy));Ok(())}
}
