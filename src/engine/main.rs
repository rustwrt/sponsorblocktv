// Author: Khải Phan
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
#[cfg(test)]
mod handoff_trial;
#[cfg(any(test, feature = "handoff-runtime"))]
mod quiesce_trial;
#[cfg(any(test, feature = "handoff-runtime"))]
mod teardown_trial;
mod ipc_v1;
#[cfg(test)]
mod signed_candidate;
#[cfg(all(test,feature="handoff-runtime"))]
mod handoff_runtime;
mod ipc_socket;
mod lounge;
mod net;
mod player;
mod statistics;
mod snooze;
mod segment_undo;
mod current_channel;
mod observability;
mod policy_preview;
mod control_writes;
mod title_metadata;
mod standalone;
#[path="../segment_modes.rs"]
mod segment_modes;
mod settings;
mod profile_registry;
#[cfg(test)]
mod profile_storage;
mod profile_projection;
mod profile_policy;
#[cfg(test)]
mod profile_runtime;
mod runtime_snapshot;
mod managed_runtime;
mod profile_offline;
use net::Result;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{Read, Write},
    os::unix::{
        fs::OpenOptionsExt,
        net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
fn socket_path() -> PathBuf {
    env::var_os("SBTV_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/run/sponsorblocktv-rust/engine.sock"))
}
fn md5(s: &str) -> String {
    openssl::hash::hash(openssl::hash::MessageDigest::md5(), s.as_bytes())
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn save(path: &Path, v: &Value) -> Result<()> {
    let tmp = path.with_extension(format!("{}.new", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        serde_json::to_writer(&mut f, v)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn valid(k: &str, v: &str) -> bool {
    match k {
        segment_modes::KEY => segment_modes::Plan::parse(v).is_some(),
        "controller_mode" => matches!(v, "standard" | "passive" | "cooperative"),
        "minimum_skip_length" => v.parse::<u32>().is_ok_and(|n| n <= 604800),
        "skip_categories" => {
            v == "none"
                || (v.len() < 200
                    && v.split(',').all(|c| {
                        matches!(
                            c,
                            "sponsor"
                                | "selfpromo"
                                | "intro"
                                | "outro"
                                | "music_offtopic"
                                | "interaction"
                                | "exclusive_access"
                                | "preview"
                                | "filler"
                                | "hook"
                        )
                    }))
        }
        "statistics" | "auto_play" | "mute_ads" | "skip_ads" | "skip_sponsorblock" | "early_audio_restore" => {
            matches!(v, "0" | "1")
        }
        "auto_mute_mode" => matches!(v, "off" | "normal" | "aggressive"),
        _ => false,
    }
}
fn policy(cfg: &Value, d: &Value, path: &Path) -> Result<Value> {
    let saved=if path.exists(){read(path)?}else{json!({})};
    resolve_policy(cfg,d,&saved)
}
fn resolve_policy(cfg:&Value,d:&Value,saved:&Value)->Result<Value>{
    let mut policy = json!({"controller_mode":"cooperative","minimum_skip_length":"1","skip_categories":"sponsor","statistics":"0","skip_ads":"1","mute_ads":"1","auto_mute_mode":"normal","early_audio_restore":"0","auto_play":"1","skip_sponsorblock":"1"});
    for (k, v) in policy.as_object_mut().unwrap() {
        for src in [cfg, d, saved] {
            let value = match &src[k] {
                Value::Bool(b) => u8::from(*b).to_string(),
                Value::Array(a) if a.is_empty() => "none".into(),
                Value::Array(a) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                Value::String(s) => s.clone(),
                n => n.to_string(),
            };
            if valid(k, &value) {
                *v = json!(value);
            }
        }
    }
    // Auto Mute precedence per tier (global, device, saved): an
    // explicit enum wins within its tier over the legacy mute_ads
    // boolean; absent means inherit; malformed enum fails closed.
    // mute_ads is kept in sync (1 only for normal) so an older binary
    // downgrades to no-mute for aggressive instead of guessing.
    let mut mode = "normal";
    for src in [cfg, d, saved] {
        if let Some(v) = src.get("auto_mute_mode") {
            mode = v.as_str().filter(|v| valid("auto_mute_mode", v)).ok_or("invalid auto mute mode")?;
        } else if let Some(v) = src.get("mute_ads") {
            match v {
                Value::Bool(true) => mode = "normal",
                Value::Bool(false) => mode = "off",
                Value::String(x) if x == "1" => mode = "normal",
                Value::String(x) if x == "0" => mode = "off",
                _ => {}
            }
        }
    }
    // Per-tier mode plan wins over a legacy automatic set. New records
    // mirror only auto categories so an older engine never skips marks.
    let mut plan = segment_modes::Plan::legacy("sponsor").unwrap();
    for src in [cfg, d, &saved] {
        if let Some(v) = src.get(segment_modes::KEY).filter(|v|*v!="inherit"){
            plan=v.as_str().and_then(segment_modes::Plan::parse).ok_or("invalid segment category modes")?;
        }else if let Some(v)=src.get("skip_categories").and_then(segment_modes::Plan::legacy_value){
            plan=v;
        }
    }
    plan.write(&mut policy);
    policy["auto_mute_mode"] = json!(mode);
    policy["mute_ads"] = json!(if mode == "normal" { "1" } else { "0" });
    settings::load_extras(&mut policy,saved);
    Ok(policy)
}
/// Keep the legacy boolean and the enum consistent on every write,
/// whichever key the backend used.
#[cfg(test)]
fn synchronize_audio_policy(p: &mut Value, key: &str, value: &str) {
    if key == "auto_mute_mode" {
        p["mute_ads"] = json!(if value == "normal" { "1" } else { "0" });
    }
    if key == "mute_ads" {
        p["auto_mute_mode"] = json!(if value == "1" { "normal" } else { "off" });
    }
}
type State = Arc<Mutex<Value>>;
/// Atomic policy representation, preserving the downgrade-safe legacy mirror.
#[cfg(test)]
fn synchronize_segment_policy(p:&mut Value,key:&str,value:&str) {
    if key==segment_modes::KEY {
        if let Some(plan)=segment_modes::Plan::parse(value){plan.write(p);}
    }else if key=="skip_categories" {
        let mut plan=segment_modes::Plan::from_policy(p);
        if let Some(auto)=segment_modes::Plan::legacy(value){plan.apply_legacy_edit(&auto);plan.write(p);}
    }
}
/// Invalidate pending metadata replies as well as visible rows, even if
/// policy A -> B -> A happens before the next player tick.
fn invalidate_segment_policy(s:&mut Value,key:&str){
    if matches!(key,segment_modes::KEY|"skip_categories"|"skip_sponsorblock"|"minimum_skip_length"){
        let epoch=s["_segment_policy_epoch"].as_u64().unwrap_or(0).wrapping_add(1);
        s["_segment_policy_epoch"]=json!(epoch);s["segments"]=json!([]);s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
        s["segment_fetch_status"]=Value::Null;s["segment_fetch_ms"]=Value::Null;
    }
}

struct Device {
    state: State,
    tx: mpsc::SyncSender<Value>,
    #[cfg(test)]
    policy: PathBuf,
}
/// Strict two-state normalization for every public snapshot, legacy
/// and v1: only proven "connected" survives, anything else (initial,
/// retrying, offline, auth, unknown) is "disconnected", with the
/// reason/retry detail kept in their own sanitized fields.
pub fn normalize_connection(s: &mut Value) {
    // Display-only scalar: omit invalid or unsafe status, never synthesize it.
    if s.get("buffered_fraction").is_some(){
        let valid=s["connection"]=="connected"&&s["playback"]==1&&s["position_known"]==true
            &&s["ad_active"]==false&&s["command_pending"]==false&&s["auto_seek_pending"]==false
            &&s["buffered_fraction"].as_f64().is_some_and(|v|v.is_finite()&&(0. ..=1.).contains(&v));
        if !valid{if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}}
    }
    if s.get("last_reported_name").is_some() || s.get("last_reported_name_source").is_some() {
        if player::valid_last_receiver_name(&s["last_reported_name"],&s["last_reported_name_source"],"").is_none(){
            s["last_reported_name"]=Value::Null;s["last_reported_name_source"]=Value::Null;
        }
    }
    if s["connection"] != "connected" {
        s["connection"] = json!("disconnected");
        for k in ["reported_name", "reported_name_source","reported_name_fields","reported_name_auth_fields","reported_name_availability_fields","reported_name_device_info_fields"] { s[k] = Value::Null; }
        s["reported_name_status"] = json!("unobserved");
        s["reported_name_device_info_status"] = json!("unobserved");
        for k in ["ad_dispatch_ms","ad_mute_ms","ad_restore_ms","ad_mute_eligible_ms","ad_mute_attempts","ad_mute_reason","ad_mute_blocked_count","ad_skip_confirm_ms","seek_confirm_ms","command_confirm_ms","segment_fetch_status","segment_fetch_ms"]{s[k]=Value::Null;}
        if !matches!(s["connection_reason"].as_str(), Some("offline" | "auth_error" | "network_error")) {
            s["connection_reason"] = Value::Null;
        }
        if s["retry_count"].as_u64().is_none() { s["retry_count"] = json!(0); }
        if s["retry_in_ms"].as_u64().is_none() { s["retry_in_ms"] = json!(0); }
    } else {
        if !matches!(s["reported_name_source"].as_str(),Some("lounge_receiver"|"lounge_device_info"))
            || s["reported_name_status"]!="available" || !s["reported_name"].is_string() {
            s["reported_name"]=Value::Null;
            s["reported_name_source"]=Value::Null;
        }
        if !matches!(s["reported_name_device_info_status"].as_str(),Some("unobserved"|"absent"|"rejected"|"available")) {
            s["reported_name_device_info_status"]=json!("unobserved");
        }
        s["reported_name_device_info_fields"]=player::public_device_info_fields(&s["reported_name_device_info_fields"]);
        for k in ["reported_name_fields","reported_name_auth_fields","reported_name_availability_fields"] {
            s[k]=player::public_name_fields(&s[k]);
        }
        s["connection_reason"] = Value::Null;
        s["retry_count"] = json!(0);
        s["retry_in_ms"] = Value::Null;
    }
}

#[cfg(test)]
fn read_shared_policy_sidecar(path:&Path)->Result<Value>{
    let saved=match fs::symlink_metadata(path){
        Ok(meta) if meta.file_type().is_file()&&meta.len()<=4096=>ipc_v1::parse(&fs::read(path)?)?,
        Ok(_)=>return Err("unsafe legacy profile policy".into()),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>json!({}),
        Err(e)=>return Err(e.into()),
    };
    if !saved.is_object(){return Err("invalid legacy policy".into())}
    Ok(saved)
}
#[cfg(test)]
fn shared_local_policy(cfg:&Value,d:&Value,path:&Path)->Result<Value>{
    // Canonical behavior wins. Validate the legacy sidecar envelope only;
    // the removed schedule has no runtime semantics.
    let _=read_shared_policy_sidecar(path)?;
    resolve_policy(cfg,d,&json!({}))
}
// A missing marker is the older backend's legacy contract. An explicitly
// present unknown/malformed marker must not silently select that contract.
#[cfg(test)]
fn shared_profile_mode(cfg:&Value)->Result<bool>{
    match cfg.get("shared_profiles_schema"){
        None=>Ok(false),
        Some(v) if v.as_u64()==Some(1)=>Ok(true),
        Some(_)=>Err("Unsupported shared profile configuration".into()),
    }
}
#[cfg(test)]
fn open_profile_runtime(dir:&Path,cfg:&Value,configured:&[Value])->Result<profile_runtime::Runtime>{
    use profile_registry::{LegacyProfile,LegacyTv};
    // Read canonical IDs first. Runtime will load and CAS the same store
    // under the existing daemon/lifecycle lock; old behavior isn't authority.
    let store=profile_storage::Store::open(dir).map_err(|_|"Shared profile storage unavailable")?;
    let known=store.load(&ipc_v1::parse,&profile_policy::normalize).map_err(|_|"Shared profile registry unavailable")?;
    let mut legacy=Vec::with_capacity(configured.len());
    for d in configured {
        let screen=d["screen_id"].as_str().ok_or("invalid configured screen")?;
        let id=md5(screen);
        let path=dir.join(format!("tv-policy-{id}.json"));
        if let Some(row)=known.as_ref().and_then(|r|r.registry.tv(&id)){
            // Validate the legacy sidecar envelope before registry reconciliation.
            let _=shared_local_policy(cfg,d,&path)?;
            legacy.push(LegacyTv{id,custom:row.custom().clone(),statistics:row.statistics(),profiles:vec![]});
            continue;
        }
        let saved=read_shared_policy_sidecar(&path)?;
        let effective=resolve_policy(cfg,d,&saved)?;
        let custom=profile_policy::from_effective(&effective).ok_or("invalid effective policy")?;
        let statistics=effective["statistics"]=="1";
        let mut profiles=Vec::new();
        if let Some(raw)=saved.get("tv_profiles"){
            if !settings::valid_profiles(raw){return Err("invalid legacy saved profiles".into())}
            for row in raw.as_array().ok_or("invalid legacy profiles")? {
                let name=row["name"].as_str().ok_or("invalid legacy profile name")?.to_owned();
                let policy=profile_policy::from_effective(&row["policies"]).ok_or("invalid legacy profile policy")?;
                let mut bytes=[0u8;16];openssl::rand::rand_bytes(&mut bytes)?;
                let profile_id=bytes.iter().map(|b|format!("{b:02x}")).collect();
                profiles.push(LegacyProfile{id:profile_id,name,policy});
            }
        }
        legacy.push(LegacyTv{id,custom,statistics,profiles});
    }
    profile_runtime::Runtime::open(dir,legacy).map_err(|_|"Shared profile registry unavailable".into())
}

fn rpc(devices: &[Device], mut req: Value, server: &mut ipc_v1::Server) -> Result<Value> {
    // Admission guard around the legacy mutation path; no update RPC yet.
    #[cfg(any(test, feature = "handoff-runtime"))]
    let _trial_mutation = if matches!(req["method"].as_str(), Some("policy" | "control")) {
        server.trial_mutation().map_err(|_| "upgrade preparation in progress")?
    } else { None };
    if req["method"] == "status" {
        let snapshots=devices.iter().map(|d|{let guard=d.state.lock().unwrap();let mut snapshot=Value::Object(guard.as_object().unwrap().iter().filter(|(k,_)| ![managed_runtime::CHANNEL,managed_runtime::VIDEO,"dry_run_active","_dry_run_session","_dry_run_write_busy","title_prefetch_diagnostics","title_queue_context_diagnostics",control_writes::WRITE_BUSY,"_runtime_segment_seek_busy","_command_ticket","_undo_segment_target","_segment_policy_epoch","_observability_history"].contains(&k.as_str())).map(|(k,v)|(k.clone(),v.clone())).collect());drop(guard);snooze::sanitize_snapshot(&mut snapshot);current_channel::sanitize_snapshot(&mut snapshot);settings::sanitize_legacy(&mut snapshot);server.add_profile_metadata(&mut snapshot);if snapshot["policy_ready"]==true{snapshot["category_edit_epoch"]=json!(server.category_epoch());}normalize_connection(&mut snapshot);snapshot}).collect::<Vec<_>>();
        let mut result=json!({"resources":server.resource_snapshot()});
        result["devices"]=Value::Array(snapshots);
        if let Some(proof)=server.applied_runtime(){result["runtime_config"]=proof;}
        return Ok(result);
    }
    if req["method"]=="policy" && !server.config_writes(){return Ok(json!({"saved":false,"error_code":"BACKEND_MANAGED"}))}
    #[cfg(test)]
    if req["method"]=="policy" && server.profiles_active(){return server.legacy_shared_policy(devices,&req).ok_or_else(||"invalid shared policy request".into())}
    for d in devices {
        let mut s = d.state.lock().unwrap();
        if s["id"] != req["id"] {
            continue;
        }
        #[cfg(test)]
        if req["method"] == "policy" {
            let key = req["key"].as_str().ok_or("key")?;
            let val = req["value"].as_str().ok_or("value")?;
            if key=="segment_category_delta" {
                let result=settings::set_category_delta(&mut s,&d.policy,server.category_epoch(),val);
                let mut p=s["policy_overrides"].clone();settings::public_policy(&mut p);
                return Ok(match result {
                    Ok(changed)=>json!({"saved":true,"changed":changed,"policies":p}),
                    Err(e)=>{
                        use settings::Error;
                        let code=match e{Error::Conflict=>"CONFLICT",Error::PolicySize=>"POLICY_SIZE_LIMIT",Error::RevisionExhausted=>"SETTINGS_REVISION_EXHAUSTED",
                            Error::Invalid=>"INVALID_ARGUMENT",_=>"UNCONFIRMED"};
                        json!({"saved":false,"error_code":code,"policies":p})
                    }
                });
            }
            if !valid(key, val) {
                return Err("invalid policy".into());
            }
            let mut p = s["policy_overrides"].clone();
            p[key] = json!(val);
            synchronize_audio_policy(&mut p, key, val);
            synchronize_segment_policy(&mut p,key,val);
            settings::commit(&mut s,&d.policy,p.clone(),true).map_err(|_|"settings save failed")?;
            let mut p=p;settings::public_policy(&mut p);
            return Ok(json!({"ok":true,"saved":true,"policies":p}));
        }
        if req["method"] != "control"
            || s["connection"] != "connected"
            || s["policy_overrides"]["controller_mode"] == "passive"
            || s["command_pending"] == true
        {
            return Err("TV unavailable or busy".into());
        }
        let validated=player::command(&s, &req)?;
        let action=req["action"].clone();
        if action=="skip_segment"{
            req["_segment_target"]=json!([s["video_id"],validated.1["newTime"]]);
        }
        let ticket=server.next_ticket().ok_or("command sequence exhausted")?;
        req["_command_ticket"]=json!(ticket);
        d.tx.try_send(req).map_err(|_| "busy")?;
        server.clear_active(&s);
        s["_command_ticket"]=json!(ticket);
        s["command_confirm_ms"]=Value::Null;
        if matches!(action.as_str(),Some("seek"|"back10"|"forward10"|"skip_segment")){s["seek_confirm_ms"]=Value::Null;}
        s["command_action"] = action;
        s["command_status"] = json!("pending");
        s["command_pending"] = json!(true);
        if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}
        return Ok(json!({"accepted":true}));
    }
    Err("Unknown device".into())
}
#[cfg(any(test, not(feature = "handoff-runtime")))]
fn serve(socket: UnixStream, devices: &[Device], server: &mut ipc_v1::Server) -> Result<()> {
    serve_inner(socket,devices,server,None)
}
fn serve_inner(mut socket: UnixStream, devices: &[Device], server: &mut ipc_v1::Server, handoff:Option<&dyn Fn(&Value)->Value>) -> Result<()> {
    if !ipc_socket::same_peer(&socket) {
        let body=serde_json::to_vec(&ipc_v1::failure(Value::Null,"PERMISSION_DENIED","Unauthorized local peer",false))?;
        ipc_socket::write_reply(&mut socket,&body,true)?;
        return Ok(());
    }
    let req=match ipc_socket::read_request(&mut socket){
        Ok(bytes)=>match ipc_v1::parse(&bytes){
            Ok(v)=>v,
            Err(_)=>{
                let body=serde_json::to_vec(&ipc_v1::failure(Value::Null,"INVALID_ARGUMENT","Malformed JSON request",false))?;
                ipc_socket::write_reply(&mut socket,&body,true)?;return Ok(())
            }
        },
        Err(e)=>{
            let (code,message)=if e.kind()==std::io::ErrorKind::InvalidData{("INVALID_ARGUMENT","Request exceeds limit")}else{("TIMEOUT","Request deadline or I/O failure")};
            let body=serde_json::to_vec(&ipc_v1::failure(Value::Null,code,message,false))?;
            ipc_socket::write_reply(&mut socket,&body,true)?;return Ok(())
        }
    };
    let v1=req.get("v").is_some();
    let reply=if v1 && req["method"]=="handoff.apply" && handoff.is_some(){
        handoff.unwrap()(&req)
    }else if v1 {server.dispatch(devices,req)}else{rpc(devices,req,server).unwrap_or_else(|e|json!({"error":e.to_string()}))};
    let body=if v1 {
        struct Bounded(Vec<u8>);
        impl Write for Bounded {
            fn write(&mut self,part:&[u8])->std::io::Result<usize>{
                if self.0.len()+part.len()>ipc_v1::MAX_RESPONSE{return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"response limit"));}
                self.0.extend_from_slice(part);Ok(part.len())
            }
            fn flush(&mut self)->std::io::Result<()>{Ok(())}
        }
        let mut out=Bounded(Vec::new());
        if serde_json::to_writer(&mut out,&reply).is_ok(){out.0}
        else{serde_json::to_vec(&ipc_v1::failure(reply["id"].clone(),"RESPONSE_TOO_LARGE","Response exceeds API limit",false))?}
    }else{serde_json::to_vec(&reply)?};
    ipc_socket::write_reply(&mut socket,&body,v1)?;
    Ok(())
}
fn run() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    if args.get(1).is_some_and(|a| a=="profiles-offline-plan") {
        if args.len()!=2 { return Err("usage".into()); }
        return profile_offline::run();
    }
    let (explicit,_standalone_owner)=match standalone::dispatch(&args[1..])?{standalone::Action::Done=>return Ok(()),standalone::Action::Legacy=>(None,None),standalone::Action::Run(dir,socket,cfg,owner)=>(Some((dir,socket,cfg)),Some(owner))};
    let socket = explicit.as_ref().map(|(_,s,_)|s.clone()).unwrap_or_else(socket_path);
    if args.get(1).is_some_and(|a| a == "core-info") {
        if args.len()!=2 {println!("{{\"error\":\"usage\"}}");std::process::exit(2);}
        println!("{}",rustwrt_cast_core::identity::engine_info());return Ok(());
    }
    if args.get(1).is_some_and(|a| a == "verify") {
        let screen = args.get(2).ok_or("screen")?;
        let token = lounge::auth(screen)?;
        for i in 0..2 {
            if i == 1 {
                thread::sleep(Duration::from_millis(800))
            }
            if lounge::online(screen, &token)? {
                println!("online");
                return Ok(());
            }
        }
        return Err("TV offline".into());
    }
    if args.get(1).is_some_and(|a| a == "rpcd") {
        match args.get(2).map(String::as_str) {
            Some("list") => {
                println!(
                    "{}",
                    json!({"status":{},"control":{"id":"","action":"","text":"","value":0},"policy":{"id":"","key":"","value":""}})
                );
                return Ok(());
            }
            Some("call") => {
                let method = args.get(3).ok_or("method")?;
                if !matches!(method.as_str(), "status" | "control" | "policy") {
                    return Err("method".into());
                }
                let mut req = if method == "status" {
                    json!({})
                } else {
                    serde_json::Deserializer::from_reader(std::io::stdin().lock().take(8192))
                        .into_iter::<Value>()
                        .next()
                        .ok_or("argument")??
                };
                let obj = req.as_object_mut().ok_or("object")?;
                obj.retain(|k, _| matches!(k.as_str(), "id" | "action" | "text" | "key" | "value"));
                obj.insert("method".to_string(), json!(method));
                let Ok(mut s) = rustwrt_cast_core::ipc_peer::connect(&socket,Duration::from_secs(3)).and_then(|s|if ipc_socket::same_peer(&s){Ok(s)}else{Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,"untrusted engine peer"))}) else {
                    println!(
                        "{}",
                        if method == "status" {
                            json!({"devices":[]})
                        } else {
                            json!({"error":"Service offline"})
                        }
                    );
                    return Ok(());
                };
                s.set_read_timeout(Some(Duration::from_secs(3)))?;
                serde_json::to_writer(&mut s, &req)?;
                s.shutdown(std::net::Shutdown::Write)?;
                std::io::copy(&mut s, &mut std::io::stdout())?;
                return Ok(());
            }
            _ => return Err("rpcd".into()),
        }
    }
    if args.get(1).is_some_and(|a| a == "rpc") {
        let mut s = rustwrt_cast_core::ipc_peer::connect(&socket,Duration::from_secs(3))?;
        if !ipc_socket::same_peer(&s){return Err("untrusted engine peer".into())}
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        s.write_all(args.get(2).ok_or("request")?.as_bytes())?;
        s.shutdown(std::net::Shutdown::Write)?;
        std::io::copy(&mut s, &mut std::io::stdout())?;
        return Ok(());
    }
    if args.get(1).is_some_and(|a| a == "self-test") {
        println!("{}",json!({"ok":true,"version":rustwrt_cast_core::identity::CORE_VERSION}));
        return Ok(());
    }
    let (dir, cfg_bytes)=match explicit{Some((dir,_,cfg))=>(dir,serde_json::to_vec(&cfg)?),None=>{let dir=PathBuf::from(args.get(1).ok_or("data directory")?);let bytes=fs::read(dir.join("config.json"))?;(dir,bytes)}};
    if env::var_os("SBTV_HANDOFF_OWNER").is_some()||env::var_os("SBTV_HANDOFF_CONFIG").is_some(){return Err("Backend-managed restart required".into())}
    let (listener,_daemon_lock)=ipc_socket::bind(&socket)?;
    let mut server=ipc_v1::Server::new()?;
    // The generated config must have a single unambiguous schema marker.
    let mut cfg:Value=ipc_v1::parse(&cfg_bytes)?;
    let managed=managed_runtime::Managed::open(&dir,&mut cfg).map_err(|_|"Backend runtime configuration unavailable")?;
    server.disable_config_writes();
    if let Some(m)=managed{server.attach_managed(m);}
    // Managed::open has finished the only startup mutation of cfg. All
    // workers share this immutable configuration; their live state and
    // managed policy/whitelist overlays remain per-device.
    let cfg=Arc::new(cfg);
    let seedpath = dir.join("controller-id");
    if !seedpath.exists() {
        let mut random = [0; 16];
        openssl::rand::rand_bytes(&mut random)?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&seedpath)?;
        for b in random {
            write!(f, "{b:02x}")?;
        }
    }
    let seed = fs::read_to_string(seedpath)?;
    if seed.len() != 32 || !seed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("controller seed".into());
    }
    let configured = cfg["devices"].as_array().ok_or("devices")?;
    if configured.len() > 64 { return Err("too many devices".into()); }
    #[cfg(feature = "handoff-runtime")]
    let gate = quiesce_trial::Coordinator::new(0..configured.len() as u32);
    #[cfg(feature = "handoff-runtime")]
    server.attach_trial_gate(gate.clone());
    let mut devices = vec![];
    for (_index, d) in configured.iter().enumerate() {
        let screen = d["screen_id"].as_str().ok_or("screen")?.to_owned();
        let id = md5(&screen);
        let controller = md5(&format!("rustwrt-sponsorblocktv:{seed}:{screen}"));
        let path = dir.join(format!("tv-policy-{id}.json"));
        let p=match server.managed_policy(&id)?{Some(p)=>p,None=>policy(&cfg,d,&path)?};
        let baseline=p.clone();
        let stats = dir.join(format!("tv-stats-{id}.json"));
        let state = Arc::new(Mutex::new(
            json!({"id":id,"name":d["name"],"config_section":d["config_section"],"connection":"disconnected","debug_capture_offline_supported":true,"connection_reason":null,"retry_count":0,"retry_in_ms":0,"policy_overrides":p,"_settings_baseline":baseline,"_settings_audio_busy":false,"policy_ready":true,"command_pending":false,"segments":[],"queue_requests":[],"controllers":[],"controller_changes":[],"volume":-1,"playback":-2}),
        ));
        server.initialize_managed_state(&mut *state.lock().unwrap());
        let (tx, rx) = mpsc::sync_channel(1);
        devices.push(Device {
            state: state.clone(),
            tx,
            #[cfg(test)]
            policy: path,
        });
        let mut player = player::Player::new(
            state,
            stats,
            cfg.clone(),
            d["offset"].as_f64().unwrap_or(0.0) / 1000.0,
        )?;
        player.init_receiver_name_cache(dir.join(format!("tv-name-{id}.json")),&screen,&id);
        server.register_debug(id, player.debug_handle())?;
        #[cfg(feature = "handoff-runtime")]
        let worker = quiesce_trial::Worker::new(gate.clone(), _index as u32);
        thread::Builder::new()
            .name("lounge".into())
            .spawn(move || {
                #[cfg(feature = "handoff-runtime")]
                lounge::run_with_gate(&mut player, rx, screen, controller, worker);
                #[cfg(not(feature = "handoff-runtime"))]
                lounge::run(&mut player, rx, screen, controller);
            })?;
    }
    // Expire debug captures even if nobody reads them again.
    rustwrt_cast_core::survey_diag::janitor(server.debug_weak_handles())?;
    for stream in listener.incoming().flatten() {
        let _=serve_inner(stream,&devices,&mut server,None);
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("SponsorBlockTV: {e}");
        std::process::exit(1)
    }
}

#[cfg(test)]
mod api_tests {
    use super::*;
    fn request(devices: &[Device], req: Value) -> Result<Value> {
        let (mut client, server) = UnixStream::pair()?;
        serde_json::to_writer(&mut client, &req)?;
        client.shutdown(std::net::Shutdown::Write)?;
        serve(server, devices, &mut ipc_v1::Server::new()?)?;
        Ok(serde_json::from_reader(client)?)
    }
    #[test]
    fn shared_profile_schema_explicit_invalid_marker_fails_closed(){
        assert!(!shared_profile_mode(&json!({})).unwrap());
        assert!(shared_profile_mode(&json!({"shared_profiles_schema":1})).unwrap());
        for marker in [json!(0),json!(2),json!(-1),json!("1"),json!(1.0),json!(true),Value::Null,json!({})]{
            assert!(shared_profile_mode(&json!({"shared_profiles_schema":marker})).is_err());
        }
        assert!(ipc_v1::parse(br#"{"shared_profiles_schema":2,"shared_profiles_schema":1}"#).is_err());
    }
    #[test]
    fn shared_startup_ignores_obsolete_behavior_and_removed_schedule()->Result<()>{
        let name=format!("sbtv-local-policy-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos());
        let path=std::env::temp_dir().join(name);
        let schedule=json!({"enabled":true,"windows":[{"days":127,"start":60,"end":120}]});
        fs::write(&path,json!({"auto_mute_mode":"obsolete","segment_category_modes":"obsolete","tv_profiles":"obsolete","automation_schedule":schedule}).to_string())?;
        let policy=shared_local_policy(&json!({}),&json!({}),&path)?;
        assert!(policy.get("automation_schedule").is_none());
        assert_eq!(policy["auto_mute_mode"],"normal");
        assert!(policy.get("tv_profiles").is_none());
        fs::write(&path,json!({"automation_schedule":{"enabled":true,"windows":[]}}).to_string())?;
        assert!(shared_local_policy(&json!({}),&json!({}),&path)?.get("automation_schedule").is_none());
        fs::remove_file(path)?;
        Ok(())
    }
    #[test]
    fn rpc_status_control_and_busy() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        let state = Arc::new(Mutex::new(
            json!({"id":"test","connection":"connected","has_next":true,"policy_overrides":{}}),
        ));
        let devices = [Device {
            state,
            tx,
            policy: PathBuf::new(),
        }];
        assert_eq!(
            request(&devices, json!({"method":"status"}))?["devices"][0]["id"],
            "test"
        );
        let req = json!({"method":"control","action":"next","id":"test"});
        assert_eq!(request(&devices, req.clone())?["accepted"], true);
        assert!(request(&devices, req)?["error"].is_string());
        assert_eq!(rx.try_recv()?["action"], "next");
        Ok(())
    }
    #[test]
    fn legacy_removed_dry_run_state_is_hidden_and_inert() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        let state = Arc::new(Mutex::new(json!({"id":"test","connection":"connected","has_next":true,"policy_overrides":{},"dry_run_active":true,"_dry_run_session":{"events":[]},"_dry_run_write_busy":false})));
        let devices = [Device { state, tx, policy: PathBuf::new() }];
        let status=request(&devices,json!({"method":"status"}))?;
        assert!(!status.to_string().contains("dry_run"));
        assert_eq!(request(&devices,json!({"method":"control","action":"next","id":"test"}))?["accepted"],true);
        assert_eq!(rx.try_recv().unwrap()["action"],"next");
        Ok(())
    }
    #[test]
    fn legacy_status_is_strictly_two_state() -> Result<()> {
        for old in ["connecting", "checking", "reconnecting", "offline", "auth_error", "junk"] {
            let mut s = json!({"connection": old, "connection_reason": "secret",
                               "retry_count": "x", "retry_in_ms": -1});
            normalize_connection(&mut s);
            assert_eq!(s["connection"], "disconnected", "{old}");
            assert!(s["connection_reason"].is_null(), "{old}");
            assert_eq!(s["retry_count"], 0);
            assert_eq!(s["retry_in_ms"], 0);
        }
        let mut s = json!({"connection": "connected", "connection_reason": "offline",
                           "retry_count": 3, "retry_in_ms": 1000});
        normalize_connection(&mut s);
        assert_eq!(s["connection"], "connected");
        assert!(s["connection_reason"].is_null());
        assert_eq!(s["retry_count"], 0);
        assert!(s["retry_in_ms"].is_null());
        // Through the legacy RPC shape itself, and control is refused
        // while disconnected.
        let (tx, _rx) = mpsc::sync_channel(1);
        let state = Arc::new(Mutex::new(json!({"id":"test","connection":"reconnecting",
            "connection_reason":"network_error","retry_count":2,"retry_in_ms":400,
            "policy_overrides":{}})));
        let devices = [Device { state, tx, policy: PathBuf::new() }];
        let status = request(&devices, json!({"method":"status"}))?;
        let d = &status["devices"][0];
        assert_eq!(d["connection"], "disconnected");
        assert_eq!(d["connection_reason"], "network_error");
        assert_eq!(d["retry_count"], 2);
        assert_eq!(d["retry_in_ms"], 400);
        assert!(request(&devices, json!({"method":"control","action":"next","id":"test"}))?["error"].is_string());
        Ok(())
    }
    #[test]
    fn legacy_snapshot_move_keeps_ui_payload_and_strips_ticket() -> Result<()> {
        let (tx,_rx)=mpsc::sync_channel(1);
        let initial=json!({"id":"test","connection":"reconnecting","connection_reason":"network_error","queue":[{"id":"fixture","title":"Fixture"}],"segments":[{"start":1,"end":2}],"policy_overrides":{"skip_ads":"1"},"_command_ticket":"private"});
        let state=Arc::new(Mutex::new(initial.clone()));
        let expected={let mut v=initial.clone();if let Some(o)=v.as_object_mut(){o.remove("_command_ticket");o.remove("_observability_history");}snooze::sanitize_snapshot(&mut v);current_channel::sanitize_snapshot(&mut v);settings::sanitize_legacy(&mut v);normalize_connection(&mut v);v};
        let devices=[Device{state:state.clone(),tx,policy:PathBuf::new()}];
        let status=request(&devices,json!({"method":"status"}))?;
        assert_eq!(status["devices"],json!([expected]));
        assert_eq!(status["resources"].as_object().unwrap().len(),2);
        assert_eq!(*state.lock().unwrap(),initial);
        Ok(())
    }
    #[test]
    fn category_plan_migrates_atomically_and_invalidates_stale_rows(){
        let path=PathBuf::from("/nonexistent/sbtv-policy-test-segments");
        let mut p=policy(&json!({"skip_categories":["sponsor","intro"]}),&json!({}),&path).unwrap();
        assert_eq!(p["skip_categories"],"sponsor,intro");
        let mut plan=p[segment_modes::KEY].as_str().unwrap().replace("intro:auto","intro:mark");
        assert!(valid(segment_modes::KEY,&plan));
        synchronize_segment_policy(&mut p,segment_modes::KEY,&plan);
        assert_eq!(p["skip_categories"],"sponsor");
        let mut state=json!({"policy_overrides":p,"segments":[{"start":10,"end":30}]});
        invalidate_segment_policy(&mut state,segment_modes::KEY);
        assert_eq!(state["segments"],json!([]));
        plan=plan.replace("intro:mark","intro:auto");
        synchronize_segment_policy(&mut state["policy_overrides"],segment_modes::KEY,&plan);
        invalidate_segment_policy(&mut state,segment_modes::KEY);
        assert_eq!(state["_segment_policy_epoch"],2);
        assert_eq!(state["policy_overrides"]["skip_categories"],"sponsor,intro");
    }
    #[test]
    fn rpc_policy_storage() -> Result<()> {
        let (tx, _) = mpsc::sync_channel(1);
        let path = env::temp_dir().join(format!(
            "sbtv-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let state = Arc::new(Mutex::new(
            json!({"id":"test","policy_overrides":{"skip_ads":"0"}}),
        ));
        let devices = [Device {
            state,
            tx,
            policy: path.clone(),
        }];
        let mut r = json!({"method":"policy","key":"skip_ads","id":"test","value":"invalid"});
        assert!(request(&devices, r.clone())?["error"].is_string());
        assert!(!path.exists());
        r["value"] = json!("1");
        assert_eq!(request(&devices, r)?["saved"], true);
        assert_eq!(read(&path)?["skip_ads"], "1");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        fs::remove_file(path)?;
        Ok(())
    }
    #[test]
    fn auto_mute_policy_tiers_and_legacy_compat() -> Result<()> {
        let missing = PathBuf::from("/nonexistent/sbtv-policy-test");
        // Legacy only.
        let p = policy(&json!({"mute_ads": "0"}), &json!({}), &missing)?;
        assert_eq!(p["auto_mute_mode"], "off"); assert_eq!(p["mute_ads"], "0");
        let p = policy(&json!({}), &json!({}), &missing)?;
        assert_eq!(p["auto_mute_mode"], "normal"); assert_eq!(p["mute_ads"], "1");
        // Explicit enum wins within its tier.
        let p = policy(&json!({"mute_ads": "1", "auto_mute_mode": "aggressive"}), &json!({}), &missing)?;
        assert_eq!(p["auto_mute_mode"], "aggressive"); assert_eq!(p["mute_ads"], "0");
        // Higher tier legacy boolean overrides lower tier enum.
        let p = policy(&json!({"auto_mute_mode": "aggressive"}), &json!({"mute_ads": true}), &missing)?;
        assert_eq!(p["auto_mute_mode"], "normal"); assert_eq!(p["mute_ads"], "1");
        // Higher tier enum overrides lower tier legacy.
        let p = policy(&json!({"mute_ads": "0"}), &json!({"auto_mute_mode": "aggressive"}), &missing)?;
        assert_eq!(p["auto_mute_mode"], "aggressive");
        // Malformed enum fails closed.
        assert!(policy(&json!({"auto_mute_mode": "loud"}), &json!({}), &missing).is_err());
        Ok(())
    }

}
