// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(target_os="linux")]
use serde_json::{json,Value};
use std::{fs,os::unix::fs::DirBuilderExt,path::PathBuf,process::{Child,Command},thread,time::{Duration,Instant,SystemTime,UNIX_EPOCH}};
const ENGINE:&str=env!("CARGO_BIN_EXE_sponsorblocktv-engine");
const BRIDGE:&str=env!("CARGO_BIN_EXE_sponsorblocktv-cast-bridge");
const CTL:&str=env!("CARGO_BIN_EXE_sponsorblocktvctl");
fn output(bin:&str,args:&[&str])->Value{
    let out=Command::new(bin).args(args).output().expect("run local CLI");
    assert!(out.status.success(),"{:?}",out.stderr);serde_json::from_slice(&out.stdout).unwrap()
}
#[test]
fn exact_identity_and_legacy_selftest(){
    let engine=output(ENGINE,&["core-info"]);
    let bridge=output(BRIDGE,&["core-info"]);
    let ctl=output(CTL,&["--json","core-info"])["result"].clone();
    assert_eq!(engine["binary"],"sponsorblocktv-engine");
    assert_eq!(bridge["binary"],"sponsorblocktv-cast-bridge");
    assert_eq!(ctl["binary"],"sponsorblocktvctl");
    for key in ["core_version","build_revision","source_sha","build_id","protocol_api","supported_protocols"]{
        assert_eq!(engine[key],bridge[key]);assert_eq!(engine[key],ctl[key]);
    }
    assert_eq!(engine["protocol_api"],2);
    assert_eq!(engine["supported_protocols"],json!([0,1]));
    assert_eq!(engine["ipc_protocols"],json!([0,1]));
    assert_eq!(bridge["ipc_protocols"],json!([]));
    assert_eq!(ctl["ipc_protocols"],json!([1]));
    for info in [&engine,&ctl]{
        assert_eq!(info["runtime_owner_schema"],1);
        assert_eq!(info["runtime_snapshot_schema"],2);
        assert!(info["handoff_api"].is_null());
        assert!(info["profiles_offline_schema"].is_null());
        assert!(info["profiles_marker_schema"].is_null());
        let methods=info["capabilities"].as_array().unwrap();
        assert!(methods.iter().any(|m|m=="runtime.config.status"));
        assert!(methods.iter().any(|m|m=="runtime.config.apply"));
        for method in ["dry_run.start","dry_run.status","dry_run.stop"] { assert!(!methods.iter().any(|m|m==method)); }
        assert_eq!(info["dry_run_removed"],true);
        assert!(methods.iter().all(|m|m.as_str().is_some_and(|s|!s.starts_with("profiles.")&&!matches!(s,"policy.set"|"settings.mutate"|"handoff.apply"))));
        assert_eq!(info["auto_mute_modes"],json!(["off","normal","aggressive"]));
        assert_eq!(info["debug_events"]["window_seconds"],60);
        assert_eq!(info["debug_events"]["max_events"],256);
        assert_eq!(info["debug_events"]["retained_events"],32);
        assert_eq!(info["debug_events"]["token_required"],false);
        assert_eq!(info["debug_events"]["premium_dismiss"],false);
        assert!(info["capabilities"].as_array().unwrap().iter().any(|c|c=="debug.events.start"));
    }
    assert!(bridge["runtime_owner_schema"].is_null());
    assert!(bridge["runtime_snapshot_schema"].is_null());
    assert!(bridge["handoff_api"].is_null());
    assert_eq!(engine["profiles_migration_inspector_schema"],1);
    assert!(ctl["profiles_migration_inspector_schema"].is_null());
    assert_eq!(bridge["auto_mute_modes"],json!([]));
    assert!(bridge["debug_events"].is_null());
    let e=output(ENGINE,&["self-test"]);let b=output(BRIDGE,&["self-test"]);
    assert_eq!(e,json!({"ok":true,"version":engine["core_version"]}));
    assert_eq!(b["ok"],true);assert_eq!(b["backend"],"rust");assert_eq!(b["version"],engine["core_version"]);
}
struct Scratch(PathBuf);
impl Drop for Scratch{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
struct Daemon(Child);
impl Drop for Daemon{fn drop(&mut self){let _=self.0.kill();let _=self.0.wait();}}
#[test]
fn actual_daemon_cli_and_legacy_empty_fixture() {
    // No configured screens: actual Unix IPC, no TV/network activity.
    let stamp=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir=Scratch(std::env::temp_dir().join(format!("sbtv-core-cli-{}-{stamp}",std::process::id())));
    fs::DirBuilder::new().mode(0o700).create(&dir.0).unwrap();
    let socket=dir.0.join("engine.sock");
    fs::write(dir.0.join("config.json"),b"{\"devices\":[]}").unwrap();
    let mut daemon=Daemon(Command::new(ENGINE).arg(&dir.0).env("SBTV_SOCKET",&socket).spawn().unwrap());
    let end=Instant::now()+Duration::from_secs(5);
    while !socket.exists(){assert!(daemon.0.try_wait().unwrap().is_none());assert!(Instant::now()<end);thread::sleep(Duration::from_millis(20));}
    let sock=socket.to_str().unwrap();
    let health=output(CTL,&["--json","--socket",sock,"health"]);assert_eq!(health["ok"],true);assert_eq!(health["result"]["service"],"running");
    assert_eq!(health["v"],1);assert_eq!(health["result"]["core"]["protocol_api"],2);assert_eq!(health["result"]["core"]["runtime_snapshot_schema"],2);
    assert_eq!(health["result"]["limits"]["request_bytes"],8192);
    assert_eq!(health["result"]["limits"]["response_bytes"],262144);
    assert_eq!(health["result"]["limits"]["debug_window_seconds"],60);
    // Debug IPC is same-UID Unix only, no token; unknown TV is NOT_FOUND.
    let dbg=Command::new(CTL).args(["--json","--socket",sock,"debug","events","start","nope"]).output().unwrap();
    assert_eq!(dbg.status.code(),Some(3));assert_eq!(serde_json::from_slice::<Value>(&dbg.stdout).unwrap()["error"]["code"],"NOT_FOUND");
    let status=output(CTL,&["--json","--socket",sock,"status"]);assert_eq!(status["result"]["devices"],json!([]));
    let v0=Command::new(ENGINE).args(["rpcd","call","status"]).env("SBTV_SOCKET",&socket).output().unwrap();
    assert!(v0.status.success());let legacy=serde_json::from_slice::<Value>(&v0.stdout).unwrap();
    assert_eq!(legacy["devices"],json!([]));assert_eq!(legacy.as_object().unwrap().len(),2);
    for resources in [&health["result"]["resources"],&status["result"]["resources"],&legacy["resources"]]{
        let fields=resources.as_object().expect("resource snapshot object");assert_eq!(fields.len(),2);
        let cpu=fields.get("cpu_percent").expect("CPU sample");
        assert!(cpu.is_null()||cpu.as_f64().is_some_and(|n|n.is_finite()&&n>=0.0));
        let rss=fields.get("memory_rss_bytes").expect("RSS sample");
        assert!(rss.is_null()||rss.as_u64().is_some_and(|n|n>0));
    }
    let listed=output(ENGINE,&["rpcd","list"]);assert_eq!(listed,json!({"status":{},"control":{"id":"","action":"","text":"","value":0},"policy":{"id":"","key":"","value":""}}));
    let duplicate=Command::new(ENGINE).arg(&dir.0).env("SBTV_SOCKET",&socket).output().unwrap();assert!(!duplicate.status.success());
    let status=output(CTL,&["--json","--socket",sock,"status"]);assert_eq!(status["result"]["devices"],json!([]));
    let bad=Command::new(CTL).args(["--json","--socket",sock,"pair","code"]).output().unwrap();
    assert_eq!(bad.status.code(),Some(8));assert_eq!(serde_json::from_slice::<Value>(&bad.stdout).unwrap()["error"]["code"],"UNSUPPORTED");
    // Exercise actual daemon's old API paths; Backend-managed config must reject before file writes.
    let config_before=fs::read(dir.0.join("config.json")).unwrap();
    let names=||{let mut v=fs::read_dir(&dir.0).unwrap().map(|e|e.unwrap().file_name()).collect::<Vec<_>>();v.sort();v};
    let before=names();
    for (n,(method,params)) in [
        ("policy.set",json!({"id":"nope","key":"statistics","value":false})),
        ("settings.mutate",json!({"id":"nope","action":"reset","revision":"epoch:0"})),
        ("profiles.list",json!({})),
        ("profiles.delete",json!({"id":"00000000000000000000000000000003","revision":"epoch:0"})),
        ("profiles.assign",json!({"tv_id":"00000000000000000000000000000001","profile_id":null,"revision":"epoch:0"})),
    ].into_iter().enumerate(){
        let req=json!({"v":1,"id":format!("blocked-{n}"),"method":method,"params":params}).to_string();
        let reply=Command::new(ENGINE).args(["rpc",req.as_str()]).env("SBTV_SOCKET",&socket).output().unwrap();
        assert!(reply.status.success());let v:Value=serde_json::from_slice(&reply.stdout).unwrap();
        assert_eq!(v["v"],1);assert_eq!(v["id"],format!("blocked-{n}"));assert_eq!(v["ok"],false);assert_eq!(v["error"]["code"],"BACKEND_MANAGED");
    }
    let req=json!({"method":"policy","id":"nope","key":"statistics","value":"1"}).to_string();
    let reply=Command::new(ENGINE).args(["rpc",req.as_str()]).env("SBTV_SOCKET",&socket).output().unwrap();
    assert!(reply.status.success());let v:Value=serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(v["saved"],false);assert_eq!(v["error_code"],"BACKEND_MANAGED");
    assert_eq!(fs::read(dir.0.join("config.json")).unwrap(),config_before);
    assert_eq!(names(),before);
}
