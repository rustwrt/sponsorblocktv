// SPDX-License-Identifier: GPL-3.0-or-later
//! Transaction boundary for local, authenticated, quiescent Core updates.
//! Existing service ownership stays intact on every failed admission.
use super::{ipc_socket,ipc_v1,quiesce_trial,signed_candidate,Result};
use serde_json::{json,Value};
use std::{fs::{self,File,OpenOptions},io::Read,os::{fd::AsRawFd,unix::{fs::{MetadataExt,OpenOptionsExt},net::UnixListener,process::CommandExt}},path::Path,process::Command,sync::Arc,time::Duration};

#[cfg(not(feature="handoff-vm-test"))]
const RUNTIME:&str="/var/run/sponsorblocktv-core";
#[cfg(feature="handoff-vm-test")]
const RUNTIME:&str="/tmp/sbtv-r13-handoff-lab/run";
#[cfg(not(feature="handoff-vm-test"))]
const PREF:&str="/etc/sponsorblocktv-core-auto-update";
#[cfg(feature="handoff-vm-test")]
const PREF:&str="/tmp/sbtv-r13-handoff-lab/preference";
#[cfg(not(feature="handoff-vm-test"))]
const REMOVING:&str="/var/run/sponsorblocktv-uninstall";
#[cfg(feature="handoff-vm-test")]
const REMOVING:&str="/tmp/sbtv-r13-handoff-lab/uninstall";
const MAX_CONFIG:u64=1048576;

fn private_read(path:&Path,max:u64)->Result<Vec<u8>>{
    let mut f=OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK).open(path)?;
    let m=f.metadata()?;
    if !m.is_file()||m.uid()!=0||m.mode()&0o7777!=0o600{return Err("unsafe handoff metadata".into());}
    let mut bytes=Vec::new();f.by_ref().take(max+1).read_to_end(&mut bytes)?;
    if bytes.len() as u64>max{return Err("handoff metadata too large".into());}
    Ok(bytes)
}
pub(super) fn config_digest(bytes:&[u8])->String{
    openssl::sha::sha256(bytes).iter().map(|b|format!("{b:02x}")).collect()
}
fn check_config(dir:&Path,expected:&str)->Result<()>{
    let bytes=private_read(&dir.join("config.json"),MAX_CONFIG)?;
    if config_digest(&bytes)!=expected{return Err("configuration changed".into());}
    Ok(())
}
// Called before the new image starts any worker. A mismatch aborts the
// candidate; the previous current link is still the supervisor's recovery image.
pub(super) fn check_inherited_config(dir:&Path,adopted:bool,loaded:&[u8])->Result<()>{
    let marker=std::env::var_os("SBTV_HANDOFF_CONFIG");
    match (adopted,marker) {
        (false,None)=>Ok(()),
        (true,Some(v))=>{
            let expected=v.to_str().ok_or("invalid config marker")?;
            if config_digest(loaded)!=expected{return Err("startup configuration changed".into());}
            check_config(dir,expected)
        },
        _=>Err("invalid handoff config marker".into()),
    }
}
#[cfg(feature="handoff-vm-test")]
pub(super) fn validate_vm_lab()->Result<()>{
    if unsafe{libc::geteuid()}!=0{return Err("VM fixture requires root".into());}
    for path in ["/tmp/sbtv-r13-handoff-lab","/tmp/sbtv-r13-handoff-lab/core",RUNTIME,
                 "/tmp/sbtv-r13-handoff-lab/data","/tmp/sbtv-r13-handoff-lab/ipc"] {
        let m=fs::symlink_metadata(path)?;
        if !m.is_dir()||m.file_type().is_symlink()||m.uid()!=0||m.mode()&0o7777!=0o700{
            return Err("unsafe VM fixture directory".into());
        }
    }
    Ok(())
}
#[cfg(feature="handoff-vm-test")]
pub(super) fn vm_lab_config(dir:&Path)->Result<Vec<u8>>{
    validate_vm_lab()?;
    if dir!=Path::new("/tmp/sbtv-r13-handoff-lab/data"){return Err("VM fixture data path".into());}
    let bytes=private_read(&dir.join("config.json"),MAX_CONFIG)?;
    let cfg:Value=serde_json::from_slice(&bytes)?;
    if cfg!=json!({"devices":[]}){return Err("VM fixture permits only empty devices".into());}
    Ok(bytes)
}
fn authorized_stage(id:&str)->Result<()>{
    #[cfg(feature="handoff-vm-test")]
    validate_vm_lab()?;
    if unsafe{libc::geteuid()}!=0{return Err("handoff requires service owner".into());}
    match fs::symlink_metadata(REMOVING){
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        _=>return Err("uninstall in progress".into()),
    }
    match fs::symlink_metadata(PREF){
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
        Ok(_)=>if private_read(Path::new(PREF),8)?.as_slice()!=b"1\n"{return Err("automatic update disabled".into());},
        Err(e)=>return Err(e.into()),
    }
    let dir=Path::new(RUNTIME);let m=fs::symlink_metadata(dir)?;
    if !m.is_dir()||m.uid()!=0||m.mode()&0o7777!=0o700{return Err("unsafe handoff directory".into());}
    let pending=private_read(&dir.join("auto-pending"),65)?;
    if pending.as_slice()!=format!("{id}\n").as_bytes(){return Err("candidate is not the staged automatic update".into());}
    Ok(())
}
pub(super) struct Runtime<'a>{
    pub(super) dir:&'a Path,
    pub(super) path:&'a Path,
    pub(super) listener:&'a UnixListener,
    pub(super) lock:&'a File,
    pub(super) gate:&'a Arc<quiesce_trial::Coordinator>,
    pub(super) config:&'a str,
}
impl Runtime<'_>{
    pub(super) fn handle(&self,request:&Value)->Value{
        let id=request["id"].as_str().filter(|s|!s.is_empty()&&s.len()<=64&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"_.:-".contains(&b)));
        let Some(id)=id else{return ipc_v1::failure(Value::Null,"INVALID_ARGUMENT","Invalid update request id",false);};
        let valid=request.as_object().is_some_and(|v|v.len()==4&&["v","id","method","params"].iter().all(|k|v.contains_key(*k)))&&request["v"]==1&&
            request["method"]=="handoff.apply"&&request["params"].as_object().is_some_and(|p|p.len()==1);
        let candidate=request["params"]["manifest"].as_str().filter(|s|s.len()==64&&s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)));
        if !valid||candidate.is_none(){return ipc_v1::failure(json!(id),"INVALID_ARGUMENT","Invalid signed update request",false);}
        let result=self.replace(candidate.unwrap());
        // Successful exec never returns. A failed or deferred attempt leaves
        // the old image in place and releases its parked workers.
        if let Err(e)=result {eprintln!("SponsorBlockTV handoff deferred: {e}");}
        ipc_v1::failure(json!(id),"BUSY","Core update deferred or not activated",true)
    }
    fn replace(&self,manifest:&str)->Result<()>{
        authorized_stage(manifest)?;
        check_config(self.dir,self.config)?;
        let (verified,engine)=signed_candidate::verify_staged(manifest)?;
        let candidate=quiesce_trial::Candidate::new(&verified.manifest,&verified.engine,&verified.source,self.config,verified.revision,1).ok_or("invalid preparation identity")?;
        // Duplicate only the two verified ownership descriptors. No other
        // executable, path, argument, or environment value comes from RPC.
        let (listener,lock)=ipc_socket::duplicate_handoff_owner(self.path,self.listener,self.lock)?;
        let generation=self.gate.prepare_candidate(Duration::from_secs(2),candidate.clone()).ok_or("upgrade preparation unavailable")?;
        if !self.gate.wait_ready(generation){self.gate.abort(generation);return Err("receivers not safely quiescent".into());}
        if let Err(e)=authorized_stage(manifest).and_then(|_|check_config(self.dir,self.config)){
            self.gate.abort(generation);return Err(e);
        }
        let Some(_lease)=self.gate.commit(generation,&candidate) else{self.gate.abort(generation);return Err("quiescence changed".into());};
        for fd in [listener.as_raw_fd(),lock.as_raw_fd()]{
            let flags=unsafe{libc::fcntl(fd,libc::F_GETFD)};
            if flags<0||unsafe{libc::fcntl(fd,libc::F_SETFD,flags&!libc::FD_CLOEXEC)}<0{return Err("could not retain service ownership".into());}
        }
        // Executable is the verified, opened regular file, never a path
        // supplied by an IPC caller. The old current link remains untouched
        // until the manager independently confirms the new engine identity.
        let executable=format!("/proc/self/fd/{}",engine.as_raw_fd());
        let error=Command::new(executable).arg(self.dir)
            .env("SBTV_HANDOFF_OWNER",format!("{}:{}",listener.as_raw_fd(),lock.as_raw_fd()))
            .env("SBTV_HANDOFF_CONFIG",self.config)
            .exec();
        Err(error.into())
    }
}
