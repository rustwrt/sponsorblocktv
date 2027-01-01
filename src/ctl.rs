// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{json, Value};
mod segment_modes;
mod profile_cli;
use std::{env, io::{self, Read, Write}, net::Shutdown, os::unix::net::UnixStream, path::{Path, PathBuf}, sync::atomic::{AtomicU32, Ordering}, thread, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
const MAX_REQ: usize = 8192;
const MAX_RESP: usize = 262144;
const TIMEOUT: Duration = Duration::from_secs(4);
static SEQ: AtomicU32 = AtomicU32::new(0);
#[derive(Debug)]
struct Failure { code: String, message: String, retryable: bool, id: Option<String> }
type Result<T> = std::result::Result<T, Failure>;
fn fail(code: &str, message: &str) -> Failure { Failure { code: code.into(), message: message.into(), retryable: false, id:None } }
fn invalid(message: &str) -> Failure { fail("INVALID_ARGUMENT", message) }
fn unsupported() -> Failure { fail("UNSUPPORTED", "operation is not supported by API v1") }
fn io_fail(e: io::Error, connect: bool) -> Failure {
    let code = match e.kind() {
        io::ErrorKind::PermissionDenied => "PERMISSION_DENIED",
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "TIMEOUT",
        _ if connect => "OFFLINE",
        _ => "UNCONFIRMED",
    };
    fail(code, if connect { "could not connect to engine" } else { "engine response unavailable; command outcome may be unknown" })
}
fn exit_code(code: &str) -> u8 { match code {
    "INVALID_ARGUMENT" => 2, "NOT_FOUND" => 3, "PERMISSION_DENIED" => 4,
    "BUSY" | "CONFLICT" | "RESOURCE_LIMIT" | "POLICY_SIZE_LIMIT" | "PROFILE_LIMIT" | "REGISTRY_SIZE_LIMIT" | "PROFILE_IN_USE" | "PROFILE_MANAGED" | "SETTINGS_REVISION_EXHAUSTED" => 5, "OFFLINE" | "NETWORK" => 6,
    "TIMEOUT" | "UNCONFIRMED" => 7, "UNSUPPORTED" | "VERSION" => 8, _ => 1,
} }
fn arg_id(s: &str) -> Result<&str> {
    if s.is_empty() || s.len() > 128 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)) { Err(invalid("invalid identifier")) } else { Ok(s) }
}
fn integer(s: &str, lo: i64, hi: i64) -> Result<i64> { s.parse::<i64>().ok().filter(|v| (lo..=hi).contains(v)).ok_or_else(|| invalid("integer out of range")) }
fn boolean(s: &str) -> Result<bool> { match s { "true" | "1" | "on" => Ok(true), "false" | "0" | "off" => Ok(false), _ => Err(invalid("expected boolean true/false")) } }
fn video(s: &str) -> Result<&str> { if s.len()==11 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) { Ok(s) } else { Err(invalid("expected 11-character YouTube video ID")) } }
fn typed_policy(k: &str, s: &str) -> Result<Value> { match k {
    "controller_mode" if matches!(s,"standard"|"passive"|"cooperative") => Ok(json!(s)),
    "auto_mute_mode" if matches!(s,"off"|"normal"|"aggressive") => Ok(json!(s)),
    "minimum_skip_length" => Ok(json!(integer(s,0,604800)?)),
    segment_modes::KEY => segment_modes::Plan::parse(s).map(|p|p.as_typed()).ok_or_else(||invalid("invalid segment category modes")),
    "skip_categories" if s=="none" => Ok(json!("none")),
    "skip_categories" => { let mut cats=Vec::new(); for c in s.split(',') {
        if !matches!(c,"sponsor"|"selfpromo"|"intro"|"outro"|"music_offtopic"|"interaction"|"exclusive_access"|"preview"|"filler"|"hook") || cats.contains(&c) { return Err(invalid("invalid or duplicate category")); } cats.push(c);
    } Ok(json!(cats)) },
    "statistics"|"auto_play"|"mute_ads"|"skip_ads"|"skip_sponsorblock"|"early_audio_restore" => Ok(json!(boolean(s)?)),
    _ => Err(invalid("invalid policy key or value")),
} }
#[derive(Debug)]
enum Command { Help, Version, Rpc(&'static str, Value), Watch(u32) }
fn playback(id: &str, args: &[&str]) -> Result<Command> {
    let id=arg_id(id)?;
    let mut p=json!({"id":id});
    match args {
        [a] if matches!(*a,"play"|"pause"|"next"|"previous"|"back10"|"forward10"|"skip_ad"|"undo_segment") => p["action"]=json!(a),
        ["volume",v] => { p["action"]=json!("volume"); p["value"]=json!(integer(v,0,100)?); },
        ["mute",v] => { p["action"]=json!("mute"); p["value"]=json!(u8::from(boolean(v)?)); },
        ["seek",v] => { p["action"]=json!("seek"); p["value"]=json!(integer(v,0,604800)?); },
        ["skip_segment",v] => { p["action"]=json!("skip_segment"); p["value"]=json!(integer(v,0,1023)?); },
        ["dpad",v] if matches!(*v,"LEFT"|"RIGHT"|"ENTER"|"UP"|"DOWN"|"BACK") => { p["action"]=json!("dpad"); p["text"]=json!(v); },
        [a,v] if matches!(*a,"play_video"|"queue_add"|"queue_next"|"queue_remove") => { p["action"]=json!(a); p["text"]=json!(video(v)?); },
        ["queue_move",v,d] => { let n=match *d { "up"|"-1" => -1, "down"|"1" => 1, _ => return Err(invalid("expected up or down")) }; p["action"]=json!("queue_move"); p["text"]=json!(video(v)?); p["value"]=json!(n); },
        _ => return Err(invalid("invalid playback command or argument")),
    } Ok(Command::Rpc("playback.control", p))
}
fn parse(args: &[&str]) -> Result<Command> { Ok(match args {
    []|["help"]|["--help"]|["-h"] => Command::Help,
    ["core-info"]|["version"]|["--version"] => Command::Version,
    ["health"] => Command::Rpc("health",json!({})),
    ["runtime","config","status"]=>Command::Rpc("runtime.config.status",json!({})),
    ["runtime","config","apply",old,old_digest,new,new_digest]=>Command::Rpc("runtime.config.apply",json!({"expected_revision":arg_id(old)?,"expected_digest":arg_id(old_digest)?,"revision":arg_id(new)?,"digest":arg_id(new_digest)?})),
    ["status"] => Command::Rpc("status",json!({})),
    ["watch"] => Command::Watch(0),
    ["watch",n] => Command::Watch(integer(n,1,10)? as u32),
    ["devices","list"] => Command::Rpc("device.list",json!({})),
    ["devices","show",id] => Command::Rpc("device.show", json!({"id":arg_id(id)?})),
    ["policy","get",id] => Command::Rpc("policy.get", json!({"id":arg_id(id)?})),
    ["policy","preview",id] => Command::Rpc("policy.preview", json!({"id":arg_id(id)?})),
    ["dry-run", verb @ ("start"|"status"|"stop"),id] => Command::Rpc(match *verb{"start"=>"dry_run.start","status"=>"dry_run.status",_=>"dry_run.stop"},json!({"id":arg_id(id)?})),
    ["policy","set",id,key,value] => Command::Rpc("policy.set",json!({"id":arg_id(id)?,"key":key,"value":typed_policy(key,value)?})),
    ["channel-context",id] => Command::Rpc("channel.source",json!({"id":arg_id(id)?})),
    ["profiles", ..] => { let (m,p)=profile_cli::parse_profiles(args).map_err(|e|invalid(e.message()))?; Command::Rpc(m,p) },
    ["settings","get",id] => Command::Rpc("settings.get",json!({"id":arg_id(id)?})),
    ["settings", action @ ("undo"|"reset"),id,revision] => Command::Rpc("settings.mutate",json!({"id":arg_id(id)?,"action":action,"revision":arg_id(revision)?})),
    ["settings", action @ ("profile.save"|"profile.apply"|"profile.delete"),id,revision,name] if !name.is_empty()&&name.len()<=64&&!name.chars().any(char::is_control) => Command::Rpc("settings.mutate",json!({"id":arg_id(id)?,"action":action,"revision":arg_id(revision)?,"name":name})),
    ["settings","preset.apply",id,revision,preset @ ("balanced"|"aggressive"|"monitor")] => Command::Rpc("settings.mutate",json!({"id":arg_id(id)?,"action":"preset.apply","revision":arg_id(revision)?,"preset":preset})),
    ["settings","schedule",id,revision,value] if value.len()<=4096 => Command::Rpc("settings.mutate",json!({"id":arg_id(id)?,"action":"schedule","revision":arg_id(revision)?,"schedule":serde_json::from_str::<Value>(value).map_err(|_|invalid("invalid schedule JSON"))?})),
    ["observability",id]=>Command::Rpc("observability.get",json!({"id":arg_id(id)?})),
    ["snooze",id,mode] if matches!(*mode,"off"|"15m"|"1h"|"video") => Command::Rpc("snooze.set",json!({"id":arg_id(id)?,"mode":mode})),
    ["playback",id,tail @ ..] => return playback(id,tail),
    ["command","status",id,cmd] => Command::Rpc("command.status",json!({"id":arg_id(id)?,"command_id":arg_id(cmd)?})),
    ["debug","events","start",id] => Command::Rpc("debug.events.start",json!({"id":arg_id(id)?})),
    ["debug","events","read",id] => Command::Rpc("debug.events.read",json!({"id":arg_id(id)?})),
    ["debug","events","stop",id] => Command::Rpc("debug.events.stop",json!({"id":arg_id(id)?})),
    ["scan"|"pair"|"config"|"stats"|"service",..] | ["devices","add"|"remove"|"rename",..] | ["policy","reset",..] => return Err(unsupported()),
    _ => return Err(invalid("unknown command or wrong argument count; see --help")),
}) }
fn request_id() -> String { let t=SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(); format!("{}-{t:x}-{}",std::process::id(),SEQ.fetch_add(1,Ordering::Relaxed)) }
fn decode(bytes: &[u8], id: &str) -> Result<Value> {
    let r:Value=serde_json::from_slice(bytes).map_err(|_| fail("UNCONFIRMED","invalid engine response"))?;
    if r["v"].as_u64()!=Some(1) { return Err(fail("VERSION","unsupported engine API version")); }
    if r["id"].as_str()!=Some(id) { return Err(fail("UNCONFIRMED","response ID did not match")); }
    match r["ok"].as_bool() {
        Some(true) if r.get("result").is_some() && r.get("error").is_none() => Ok(r),
        Some(false) if r.get("result").is_none() => { let e=&r["error"]; let code=e["code"].as_str().ok_or_else(|| fail("UNCONFIRMED","malformed response error"))?; let message=e["message"].as_str().ok_or_else(|| fail("UNCONFIRMED","malformed response error"))?; let retryable=e["retryable"].as_bool().ok_or_else(|| fail("UNCONFIRMED","malformed response error"))?; Err(Failure {code:code.into(),message:message.into(),retryable,id:Some(id.into())}) },
        _=>Err(fail("UNCONFIRMED","malformed response envelope")),
    }
}
fn exchange(mut s: UnixStream, method: &str, params: Value) -> Result<Value> {
    let id=request_id();
    let result=(|| {
    let req=serde_json::to_vec(&json!({"v":1,"id":id,"method":method,"params":params})).map_err(|_| invalid("could not encode request"))?;
    if req.len()>MAX_REQ { return Err(invalid("request too large")); }
    let deadline=Instant::now()+TIMEOUT;
    s.set_write_timeout(Some(TIMEOUT)).map_err(|e|io_fail(e,false))?;
    s.write_all(&req).and_then(|_|s.shutdown(Shutdown::Write)).map_err(|e|io_fail(e,false))?;
    let mut data=Vec::new(); let mut buf=[0u8;8192];
    loop { let left=deadline.saturating_duration_since(Instant::now()); if left.is_zero(){return Err(fail("TIMEOUT","engine response deadline expired; do not retry a mutation blindly"));}
        s.set_read_timeout(Some(left)).map_err(|e|io_fail(e,false))?;
        let n=match s.read(&mut buf) {Ok(n)=>n,Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,Err(e)=>return Err(io_fail(e,false))}; if n==0{break;}
        if data.len()+n>MAX_RESP{return Err(fail("RESPONSE_TOO_LARGE","response exceeds API limit"));} data.extend_from_slice(&buf[..n]);
    } decode(&data,&id)
    })();
    result.map_err(|mut e:Failure|{if e.id.is_none(){e.id=Some(id);}e})
}
fn call(path:&Path, method:&str, params:Value)->Result<Value>{
    let s=rustwrt_cast_core::ipc_peer::connect(path,TIMEOUT).map_err(|e|io_fail(e,true))?;
    if !rustwrt_cast_core::ipc_peer::same_uid(&s){return Err(fail("PERMISSION_DENIED","Untrusted engine peer"));}
    exchange(s,method,params)
}
const HELP:&str="sponsorblocktvctl [--json] [--socket PATH] COMMAND\n  version | core-info | health | status | watch [COUNT]\n  devices list | devices show ID\n  policy get ID | policy preview ID\n  dry-run start|status|stop ID (ephemeral per-TV simulation)\n  runtime config status | runtime config apply EXPECTED_REV EXPECTED_DIGEST REV DIGEST\n  snooze ID off|15m|1h|video\n  settings get ID (read-only effective settings)\n  channel-context ID (local read-only current-video proof)\n  observability ID (local activity/history snapshot)\n  playback ID play|pause|next|previous|back10|forward10|skip_ad|undo_segment\n  playback ID volume N|mute BOOL|seek SECONDS|skip_segment N|dpad KEY\n  playback ID play_video|queue_add|queue_next|queue_remove VIDEO_ID\n  playback ID queue_move VIDEO_ID up|down\n  command status ID COMMAND_ID\n  debug events start|read|stop ID (60s, 256 events, last 32 sanitized; same-UID Unix IPC, no token)\n  connection is exactly connected|disconnected; connection_reason (null|offline|auth_error|network_error), retry_count and retry_in_ms are separate fields\n  scan/pair/config/stats/service and device mutations not supported in API v1.\n  watch polls every 2 seconds; --json requires finite COUNT 1..10.\n  Playback acceptance does not confirm execution; check command status.\n";
fn local_success(result:Value)->Value{json!({"v":1,"id":null,"ok":true,"result":result})}
fn execute(path:&Path,cmd:Command,machine:bool)->Result<Value>{match cmd{
    Command::Help=>Ok(local_success(json!({"help":HELP}))),
    Command::Version=>Ok(local_success(rustwrt_cast_core::identity::info("sponsorblocktvctl",rustwrt_cast_core::identity::ENGINE_METHODS))),
    Command::Rpc(m,p)=>call(path,m,p),
    Command::Watch(n)=>{if machine&&n==0{return Err(invalid("JSON watch requires COUNT 1..10"));}let mut samples=Vec::new();let mut count=0u64;loop{let r=call(path,"status",json!({}))?;if machine{samples.push(r["result"].clone());}else{println!("{}",serde_json::to_string_pretty(&r["result"]).unwrap());}count=count.saturating_add(1);if n!=0&&count==u64::from(n){break;}thread::sleep(Duration::from_secs(2));}Ok(local_success(json!({"samples":samples})))},
}}
fn run(args:&[String],machine:bool)->Result<Option<Value>>{
    let mut path=env::var_os("SBTV_SOCKET").map(PathBuf::from).unwrap_or_else(||PathBuf::from("/var/run/sponsorblocktv-rust/engine.sock"));
    let mut i=0;while i<args.len(){match args[i].as_str(){"--json"=>i+=1,"--socket"=>{i+=1;path=PathBuf::from(args.get(i).ok_or_else(||invalid("missing socket path"))?);i+=1;},_=>break,}}
    let parts:Vec<_>=args[i..].iter().map(String::as_str).collect();let cmd=parse(&parts)?;let watching=matches!(&cmd,Command::Watch(_));let v=execute(&path,cmd,machine)?;if watching&&!machine{Ok(None)}else{Ok(Some(v))}
}
fn main()->std::process::ExitCode{
    let args:Vec<String>=env::args().skip(1).collect();let machine=args.iter().any(|a|a=="--json");
    match run(&args,machine){
        Ok(Some(v))=>{if machine{println!("{v}");}else if let Some(h)=v["result"]["help"].as_str(){print!("{h}");}else{println!("{}",serde_json::to_string_pretty(&v["result"]).unwrap());}std::process::ExitCode::SUCCESS},
        Ok(None)=>std::process::ExitCode::SUCCESS,
        Err(e)=>{let code=exit_code(&e.code);if machine{println!("{}",json!({"v":1,"id":e.id,"ok":false,"error":{"code":e.code,"message":e.message,"retryable":e.retryable}}));}else{eprintln!("{}: {}",e.code,e.message);}std::process::ExitCode::from(code)}
    }
}
#[cfg(test)]mod tests{use super::*;
#[test]fn typed(){let Command::Rpc(m,p)=parse(&["policy","set","dev","skip_ads","true"]).unwrap()else{panic!()};assert_eq!(m,"policy.set");assert_eq!(p["value"],true);assert!(parse(&["policy","set","dev","skip_categories","sponsor,sponsor"]).is_err());let Command::Rpc(_,p)=parse(&["policy","set","dev","skip_categories","sponsor,intro"]).unwrap()else{panic!()};assert_eq!(p["value"],json!(["sponsor","intro"]));}
#[test]fn debug_and_auto_mute_parse(){let Command::Rpc(m,p)=parse(&["debug","events","start","dev"]).unwrap()else{panic!()};assert_eq!(m,"debug.events.start");assert_eq!(p,json!({"id":"dev"}));let Command::Rpc(m,_)=parse(&["debug","events","read","dev"]).unwrap()else{panic!()};assert_eq!(m,"debug.events.read");let Command::Rpc(m,_)=parse(&["debug","events","stop","dev"]).unwrap()else{panic!()};assert_eq!(m,"debug.events.stop");assert!(parse(&["debug","events","start"]).is_err());assert!(parse(&["debug","events","start","dev","token"]).is_err());let Command::Rpc(_,p)=parse(&["policy","set","dev","auto_mute_mode","aggressive"]).unwrap()else{panic!()};assert_eq!(p["value"],"aggressive");assert!(parse(&["policy","set","dev","auto_mute_mode","loud"]).is_err());}
#[test]fn invalid_and_unsupported(){assert!(parse(&["playback","dev","volume","101"]).is_err());assert!(parse(&["playback","dev","seek","-1"]).is_err());assert!(parse(&["playback","dev","queue_add","x"]).is_err());assert_eq!(parse(&["pair","code"]).unwrap_err().code,"UNSUPPORTED");assert_eq!(exit_code("CONFLICT"),5);}
#[test]fn bad_response(){assert_eq!(decode(br#"{"v":1,"id":"wrong","ok":true,"result":{}}"#,"correct").unwrap_err().code,"UNCONFIRMED");assert_eq!(decode(br#"{"v":1,"id":"correct","ok":false,"error":{"code":"BUSY","message":"busy","retryable":true}}"#,"correct").unwrap_err().code,"BUSY");assert!(decode(br#"{"v":1,"id":"correct","ok":true}"#,"correct").is_err());}
#[test]fn settings_capacity_errors_keep_json_identity(){
    for (code,retryable) in [("POLICY_SIZE_LIMIT",false),("PROFILE_LIMIT",false),("SETTINGS_REVISION_EXHAUSTED",false),("RESOURCE_LIMIT",true)] {
        let bytes=serde_json::to_vec(&json!({"v":1,"id":"req","ok":false,"error":{"code":code,"message":"limit","retryable":retryable}})).unwrap();
        let err=decode(&bytes,"req").unwrap_err();
        assert_eq!(err.code,code);assert_eq!(err.retryable,retryable);
        assert_eq!(err.id.as_deref(),Some("req"));assert_eq!(exit_code(&err.code),5);
    }
}
#[test]fn socket_exchange(){let(c,mut s)=UnixStream::pair().unwrap();let worker=thread::spawn(move||{let mut b=Vec::new();s.read_to_end(&mut b).unwrap();let r:Value=serde_json::from_slice(&b).unwrap();assert_eq!(r["method"],"status");serde_json::to_writer(&mut s,&json!({"v":1,"id":r["id"],"ok":true,"result":{"devices":[{"id":"dev","connection":"disconnected","connection_reason":"offline","retry_count":2,"retry_in_ms":1000,"policy_overrides":{"auto_mute_mode":"aggressive","mute_ads":"0"}}]}})).unwrap();});let r=exchange(c,"status",json!({})).unwrap();assert_eq!(r["result"]["devices"],json!([{"id":"dev","connection":"disconnected","connection_reason":"offline","retry_count":2,"retry_in_ms":1000,"policy_overrides":{"auto_mute_mode":"aggressive","mute_ads":"0"}}]));worker.join().unwrap();}
#[test]fn two_state_help(){assert!(HELP.contains("connection is exactly connected|disconnected"));assert!(HELP.contains("retry_count"));assert!(!HELP.contains("checking"));assert!(!HELP.contains("reconnecting"));}
}
