// SPDX-License-Identifier: GPL-3.0-or-later
//! Private Linux Unix-domain socket and daemon ownership lock.
use super::Result;
use std::{fs::{self,File,OpenOptions}, io::{self,Read,Write}, os::{fd::AsRawFd,unix::{fs::{DirBuilderExt,FileTypeExt,MetadataExt,OpenOptionsExt,PermissionsExt},net::{UnixListener,UnixStream}}},path::Path,time::{Duration,Instant}};
use super::ipc_v1::{MAX_REQUEST,MAX_RESPONSE};
fn uid()->u32 {unsafe{libc::geteuid()}}
pub fn same_peer(s:&UnixStream)->bool {rustwrt_cast_core::ipc_peer::same_uid(s)}
fn trusted_ancestors(path:&Path)->Result<()> {
    // Canonical ancestors may be root- or daemon-owned. Writable-by-others
    // directories are accepted only with the sticky bit (e.g. /tmp).
    for a in path.ancestors(){
        let m=fs::symlink_metadata(a)?;
        let mode=m.permissions().mode();
        if !m.file_type().is_dir()||!(m.uid()==0||m.uid()==uid())||(mode&0o022!=0&&mode&0o1000==0){
            return Err("untrusted socket ancestor".into());
        }
    }
    Ok(())
}
pub fn bind(path:&Path)->Result<(UnixListener,File)>{
    let folder=path.parent().filter(|p|!p.as_os_str().is_empty()&&p.is_absolute()&&p.parent().is_some()).ok_or("invalid socket directory")?;
    let socket_name=path.file_name().ok_or("invalid socket path")?;
    let parent=folder.parent().ok_or("invalid socket parent")?.canonicalize()?;
    trusted_ancestors(&parent)?;
    let folder=parent.join(folder.file_name().ok_or("invalid socket folder")?);
    let path=folder.join(socket_name);
    if socket_name=="daemon.lock" {return Err("invalid socket name".into());}
    match fs::symlink_metadata(&folder){
        Ok(_)=>{},
        Err(e) if e.kind()==io::ErrorKind::NotFound=>{
            match fs::DirBuilder::new().mode(0o700).create(&folder){Ok(())=>{},Err(e) if e.kind()==io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(e.into())}
        },
        Err(e)=>return Err(e.into()),
    }
    let meta=fs::symlink_metadata(&folder)?;
    if !meta.file_type().is_dir()||meta.uid()!=uid()||meta.permissions().mode()&0o777!=0o700{return Err("socket directory must be private and owned".into());}
    // The private directory prevents other users replacing its entries. Never
    // delete the lock file: a process holding its inode owns this daemon slot.
    let lock=OpenOptions::new().read(true).write(true).create(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW|libc::O_CLOEXEC).open(folder.join("daemon.lock"))?;
    let meta=lock.metadata()?;
    if !meta.file_type().is_file()||meta.uid()!=uid()||meta.permissions().mode()&0o777!=0o600{return Err("unsafe daemon lock".into());}
    if unsafe{libc::flock(lock.as_raw_fd(),libc::LOCK_EX|libc::LOCK_NB)}!=0{return Err("already running or lock unavailable".into());}
    match fs::symlink_metadata(&path){
        Ok(m)=>{
            if !m.file_type().is_socket()||m.uid()!=uid(){return Err("refusing unsafe socket entry".into());}
            // A legacy daemon doesn't hold the new lock. Never remove a live
            // listener, even while migrating from the old daemon.
            match rustwrt_cast_core::ipc_peer::connect(&path,Duration::from_secs(1)){
                Ok(_)=>return Err("already running".into()),
                Err(e) if e.kind()==io::ErrorKind::ConnectionRefused=>fs::remove_file(&path)?,
                Err(_)=>return Err("socket state uncertain; not removing".into()),
            }
        },
        Err(e) if e.kind()==io::ErrorKind::NotFound=>{},
        Err(e)=>return Err(e.into()),
    }
    let listener=UnixListener::bind(&path)?;
    fs::set_permissions(&path,fs::Permissions::from_mode(0o600))?;
    Ok((listener,lock))
}
// Validate the inherited ownership metadata before the new image is allowed
// to serve. The caller must supply the real listener and daemon lock objects;
// a public status flag, path string or arbitrary descriptor is not ownership.
#[cfg(all(test,feature="handoff-runtime"))]
pub(super) fn validate_handoff_owner(path:&Path,listener:&UnixListener,lock:&File)->Result<()> {
    let folder=path.parent().filter(|p|p.is_absolute()&&p.parent().is_some()).ok_or("invalid socket directory")?;
    let parent=folder.parent().ok_or("invalid socket parent")?.canonicalize()?;
    trusted_ancestors(&parent)?;
    let folder=parent.join(folder.file_name().ok_or("invalid socket directory")?);
    let entry=folder.join(path.file_name().ok_or("invalid socket path")?);
    let dir=fs::symlink_metadata(&folder)?;
    if !dir.is_dir()||dir.uid()!=uid()||dir.mode()&0o7777!=0o700{return Err("invalid inherited socket directory".into());}
    let s=fs::symlink_metadata(&entry)?;
    if !s.file_type().is_socket()||s.uid()!=uid()||s.mode()&0o7777!=0o600{return Err("invalid inherited socket entry".into());}
    if listener.local_addr()?.as_pathname()!=Some(entry.as_path()){return Err("inherited socket path mismatch".into());}
    let mut accepting:libc::c_int=0;
    let mut len=std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    if unsafe{libc::getsockopt(listener.as_raw_fd(),libc::SOL_SOCKET,libc::SO_ACCEPTCONN,(&mut accepting as *mut libc::c_int).cast(),&mut len)}!=0||accepting!=1{return Err("inherited socket not listening".into());}
    let path_meta=fs::symlink_metadata(folder.join("daemon.lock"))?;
    let fd_meta=lock.metadata()?;
    if !path_meta.is_file()||!fd_meta.is_file()||path_meta.uid()!=uid()||fd_meta.uid()!=uid()||
       path_meta.mode()&0o7777!=0o600||fd_meta.mode()&0o7777!=0o600||
       path_meta.dev()!=fd_meta.dev()||path_meta.ino()!=fd_meta.ino(){return Err("inherited daemon lock mismatch".into());}
    if unsafe{libc::flock(lock.as_raw_fd(),libc::LOCK_EX|libc::LOCK_NB)}!=0{return Err("inherited daemon lock unavailable".into());}
    Ok(())
}
// Duplicate exclusively for the handoff transaction. Ordinary service ownership
// remains unchanged if a candidate cannot start.
#[cfg(all(test,feature="handoff-runtime"))]
pub(super) fn duplicate_handoff_owner(path:&Path,listener:&UnixListener,lock:&File)->Result<(UnixListener,File)> {
    use std::os::fd::FromRawFd;
    validate_handoff_owner(path,listener,lock)?;
    let l=unsafe{libc::fcntl(listener.as_raw_fd(),libc::F_DUPFD_CLOEXEC,7)};
    if l<0{return Err("cannot duplicate listener".into());}
    let listener=unsafe{UnixListener::from_raw_fd(l)};
    let f=unsafe{libc::fcntl(lock.as_raw_fd(),libc::F_DUPFD_CLOEXEC,7)};
    if f<0{return Err("cannot duplicate daemon lock".into());}
    let lock=unsafe{File::from_raw_fd(f)};
    validate_handoff_owner(path,&listener,&lock)?;
    Ok((listener,lock))
}
// Adopt only the two descriptors handed over by an earlier engine image.
// Missing marker means a conventional startup; malformed ownership fails closed.
#[cfg(all(test,feature="handoff-runtime"))]
pub(super) fn take_handoff_owner(path:&Path)->Result<Option<(UnixListener,File)>> {
    use std::os::fd::FromRawFd;
    let Some(raw)=std::env::var_os("SBTV_HANDOFF_OWNER") else{return Ok(None);};
    let raw=raw.to_str().ok_or("invalid handoff marker")?;
    let (left,right)=raw.split_once(':').ok_or("invalid handoff marker")?;
    let listener_fd=left.parse::<libc::c_int>()?;
    let lock_fd=right.parse::<libc::c_int>()?;
    if listener_fd<7||lock_fd<7||listener_fd==lock_fd{return Err("invalid inherited descriptor pair".into());}
    for fd in [listener_fd,lock_fd]{
        let flags=unsafe{libc::fcntl(fd,libc::F_GETFD)};
        if flags<0{return Err("missing inherited descriptor".into());}
        if unsafe{libc::fcntl(fd,libc::F_SETFD,flags|libc::FD_CLOEXEC)}<0{return Err("cannot protect inherited descriptor".into());}
    }
    let listener=unsafe{UnixListener::from_raw_fd(listener_fd)};
    let lock=unsafe{File::from_raw_fd(lock_fd)};
    validate_handoff_owner(path,&listener,&lock)?;
    Ok(Some((listener,lock)))
}
// EOF framing remains compatible with existing rpcd clients. Bound total
// request bytes and total time, not a resettable read timeout per chunk.
pub fn read_request(s:&mut UnixStream)->io::Result<Vec<u8>>{
    let deadline=Instant::now()+Duration::from_secs(1);
    let mut data=Vec::new();let mut buf=[0u8;1024];
    loop{
        let left=deadline.saturating_duration_since(Instant::now());
        if left.is_zero(){return Err(io::Error::new(io::ErrorKind::TimedOut,"request deadline"));}
        s.set_read_timeout(Some(left))?;
        match s.read(&mut buf){
            Ok(0)=>return Ok(data),
            Ok(n)=>{if data.len()+n>MAX_REQUEST{return Err(io::Error::new(io::ErrorKind::InvalidData,"request too large"));}data.extend_from_slice(&buf[..n]);},
            Err(e) if e.kind()==io::ErrorKind::Interrupted=>{},
            Err(e)=>return Err(e),
        }
    }
}
pub fn write_reply(s:&mut UnixStream,bytes:&[u8],bounded:bool)->io::Result<()>{
    if bounded&&bytes.len()>MAX_RESPONSE{return Err(io::Error::new(io::ErrorKind::InvalidData,"response too large"));}
    let deadline=Instant::now()+Duration::from_secs(1);let mut offset=0;
    while offset<bytes.len(){
        let left=deadline.saturating_duration_since(Instant::now());
        if left.is_zero(){return Err(io::Error::new(io::ErrorKind::TimedOut,"response deadline"));}
        s.set_write_timeout(Some(left))?;
        match s.write(&bytes[offset..]){
            Ok(0)=>return Err(io::Error::new(io::ErrorKind::WriteZero,"response write")),
            Ok(n)=>offset+=n,
            Err(e) if e.kind()==io::ErrorKind::Interrupted=>{},
            Err(e)=>return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    struct Scratch(std::path::PathBuf);
    impl Scratch{
        fn new()->Self {
            let n=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let p=std::env::temp_dir().join(format!("sbtv-ipc-{}-{n}",std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&p).unwrap();Self(p)
        }
    }
    impl Drop for Scratch {fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
    #[test]
    fn private_socket_lock_and_stale_socket(){
        let d=Scratch::new();let path=d.0.join("engine.sock");
        let (listener,lock)=bind(&path).unwrap();assert_eq!(fs::metadata(&path).unwrap().permissions().mode()&0o777,0o600);
        assert!(bind(&path).is_err());drop(listener);drop(lock);
        let (_listener,_lock)=bind(&path).unwrap();
    }
    #[test]
    fn unsafe_socket_or_directory_not_removed(){
        let d=Scratch::new();let target=d.0.join("target");fs::write(&target,b"keep").unwrap();
        let path=d.0.join("engine.sock");symlink(&target,&path).unwrap();assert!(bind(&path).is_err());assert_eq!(fs::read(&target).unwrap(),b"keep");
        let insecure=d.0.join("insecure");fs::DirBuilder::new().mode(0o700).create(&insecure).unwrap();fs::set_permissions(&insecure,fs::Permissions::from_mode(0o777)).unwrap();
        assert!(bind(&insecure.join("nested").join("engine.sock")).is_err());
    }
    #[test]
    fn peer_and_exact_frame_bound(){
        let (mut client,mut server)=UnixStream::pair().unwrap();assert!(same_peer(&server));
        client.write_all(&vec![b'x';MAX_REQUEST+1]).unwrap();client.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(read_request(&mut server).unwrap_err().kind(),io::ErrorKind::InvalidData);
        let (mut client,mut server)=UnixStream::pair().unwrap();client.write_all(b"{}").unwrap();client.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(read_request(&mut server).unwrap(),b"{}");
    }
}
