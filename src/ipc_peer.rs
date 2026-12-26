// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux local-only credential check and bounded nonblocking socket connect.
use std::{io,os::{fd::{AsRawFd,FromRawFd,OwnedFd},unix::{ffi::OsStrExt,net::UnixStream}},path::Path,time::{Duration,Instant}};
pub fn same_uid(s:&UnixStream)->bool {
    #[cfg(target_os="linux")]
    {
        let mut cred=libc::ucred{pid:0,uid:0,gid:0};
        let mut len=std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc=unsafe{libc::getsockopt(s.as_raw_fd(),libc::SOL_SOCKET,libc::SO_PEERCRED,(&mut cred as *mut libc::ucred).cast(),&mut len)};
        rc==0 && len as usize==std::mem::size_of::<libc::ucred>() && cred.uid==unsafe{libc::geteuid()}
    }
    #[cfg(not(target_os="linux"))]
    {let _=s;false}
}
#[cfg(target_os="linux")]
pub fn connect(path:&Path,timeout:Duration)->io::Result<UnixStream>{
    let bytes=path.as_os_str().as_bytes();
    // AF_UNIX pathname, not abstract sockets. Never truncate.
    let mut addr:libc::sockaddr_un=unsafe{std::mem::zeroed()};
    if bytes.is_empty()||bytes.contains(&0)||bytes.len()>=addr.sun_path.len(){return Err(io::Error::new(io::ErrorKind::InvalidInput,"invalid socket path"));}
    addr.sun_family=libc::AF_UNIX as libc::sa_family_t;
    for (dst,src) in addr.sun_path.iter_mut().zip(bytes){*dst=*src as libc::c_char;}
    let raw=unsafe{libc::socket(libc::AF_UNIX,libc::SOCK_STREAM|libc::SOCK_CLOEXEC|libc::SOCK_NONBLOCK,0)};
    if raw<0{return Err(io::Error::last_os_error())}
    let fd=unsafe{OwnedFd::from_raw_fd(raw)};
    let len=(std::mem::offset_of!(libc::sockaddr_un,sun_path)+bytes.len()+1) as libc::socklen_t;
    let rc=unsafe{libc::connect(fd.as_raw_fd(),(&addr as *const libc::sockaddr_un).cast(),len)};
    if rc!=0 {
        let err=io::Error::last_os_error();
        // Full Unix backlog may report EAGAIN, not EINPROGRESS. Fail fast; no
        // automatic retries or duplicate transport operations.
        if err.raw_os_error()!=Some(libc::EINPROGRESS){return Err(err)}
        let deadline=Instant::now()+timeout;
        loop {
            let left=deadline.saturating_duration_since(Instant::now());
            if left.is_zero(){return Err(io::Error::new(io::ErrorKind::TimedOut,"socket connect deadline"));}
            let mut p=libc::pollfd{fd:fd.as_raw_fd(),events:libc::POLLOUT,revents:0};
            let rc=unsafe{libc::poll(&mut p,1,left.as_millis().min(i32::MAX as u128).max(1) as i32)};
            if rc==0{return Err(io::Error::new(io::ErrorKind::TimedOut,"socket connect deadline"))}
            if rc<0{let e=io::Error::last_os_error();if e.kind()==io::ErrorKind::Interrupted{continue}return Err(e)}
            let mut error:libc::c_int=0;let mut n=std::mem::size_of_val(&error) as libc::socklen_t;
            if unsafe{libc::getsockopt(fd.as_raw_fd(),libc::SOL_SOCKET,libc::SO_ERROR,(&mut error as *mut libc::c_int).cast(),&mut n)}!=0{return Err(io::Error::last_os_error())}
            if error!=0{return Err(io::Error::from_raw_os_error(error))}
            break;
        }
    }
    let s=UnixStream::from(fd);s.set_nonblocking(false)?;Ok(s)
}

#[cfg(not(target_os="linux"))]
pub fn connect(_path:&Path,_timeout:Duration)->io::Result<UnixStream>{Err(io::Error::new(io::ErrorKind::Unsupported,"Linux peer credentials required"))}
