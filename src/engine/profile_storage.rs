// SPDX-License-Identifier: GPL-3.0-or-later
//! Local durable storage for the shared profile registry. The fixed data-dir
//! location comes from trusted daemon configuration, never from UI/RPC.
//! Caller must hold the existing exclusive daemon/writer admission across
//! load/stage/commit. All backup, re-pair and restore writers must cooperate;
//! the byte precondition is NOT a lock against an unrelated root process.
use super::profile_registry::{self,Registry,MAX_REGISTRY_BYTES};
use serde_json::Value;
use std::{
    ffi::{CStr,CString},
    fs::{File,Metadata,OpenOptions,Permissions},
    io::{self,Read,Write},
    os::unix::{
        fs::{MetadataExt,OpenOptionsExt,PermissionsExt},
        io::{AsRawFd,FromRawFd},
    },
    path::Path,
    sync::atomic::{AtomicU32,Ordering},
};

const FILE_NAME:&[u8]=b"profiles-v1.json\0";
const MARKER_NAME:&[u8]=b"profiles-v1.seeded\0";
const MARKER_CONTENT:&[u8]=b"profiles-v1\n";
const TEMP_ATTEMPTS:usize=32;
static TEMP_SEQ:AtomicU32=AtomicU32::new(0);

fn marker_name()->&'static CStr {
    CStr::from_bytes_with_nul(MARKER_NAME).expect("fixed NUL-terminated name")
}
fn file_name()->&'static CStr {
    CStr::from_bytes_with_nul(FILE_NAME).expect("fixed NUL-terminated name")
}

#[derive(Debug)]
pub enum Error {
    // Environment is not suitable for private registry storage. Never chmod
    // an unexpected user directory or continue with less restrictive perms.
    UnsafeDirectory,
    UnsafeFile,
    // A durable initialization sentinel survives a missing registry. Never
    // treat this state as a first migration from stale legacy sidecars.
    MissingInitializedRegistry,
    TooLarge,
    Parse,
    InvalidRegistry(profile_registry::Error),
    // Prior file missing/changed or changed during a read. Never replace an
    // unrelated or corrupt file based on an earlier stale snapshot.
    Conflict,
    Io{phase:&'static str,source:io::Error},
}
fn io_error(phase:&'static str,source:io::Error)->Error {Error::Io{phase,source}}

// Exact byte token. It carries no file path and cannot be constructed by a
// caller from arbitrary JSON. Do not put the contents in diagnostics.
#[derive(Clone)]
pub struct Snapshot { bytes:Vec<u8> }
impl std::fmt::Debug for Snapshot {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.debug_struct("Snapshot").field("bytes",&self.bytes.len()).finish()
    }
}
#[derive(Clone,Debug)]
pub enum Expected {
    Missing,
    Present(Snapshot),
}
pub struct Loaded {
    pub registry:Registry,
    pub snapshot:Snapshot,
}
impl std::fmt::Debug for Loaded {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.debug_struct("Loaded").field("revision",&self.registry.revision()).field("snapshot",&self.snapshot).finish()
    }
}

#[derive(Debug)]
pub enum CommitOutcome {
    Durable(Snapshot),
    // rename already succeeded. The published registry is this new snapshot.
    // Caller MUST publish matching memory, even when returning UNCONFIRMED
    // externally. A crash before durability is uncertain; do not claim old
    // state or retry the mutation automatically.
    DurabilityUncertain{snapshot:Snapshot,source:io::Error},
}

pub struct Store {
    // Pin the opened private directory, avoiding path re-resolution for
    // reads, writes, cleanup or rename. Trusted ancestor hierarchy is an
    // integration assumption. Last component must not be a symlink.
    dir:File,
    owner:u32,
}
impl Store {
    pub fn open(dir:&Path)->Result<Self,Error> {
        // Production service and all storage objects must be root-owned.
        if unsafe{libc::geteuid()}!=0 {return Err(Error::UnsafeDirectory)}
        Self::open_owned(dir,0)
    }
    // Runtime integration tests exercise real local storage as the fixture
    // UID. Production always requires euid 0 through Store::open.
    #[cfg(test)]
    pub(super) fn open_test(dir:&Path)->Result<Self,Error> {
        Self::open_owned(dir,unsafe{libc::geteuid()})
    }
    fn open_owned(dir:&Path,owner:u32)->Result<Self,Error> {
        let d=OpenOptions::new().read(true)
            .custom_flags(libc::O_DIRECTORY|libc::O_NOFOLLOW|libc::O_CLOEXEC)
            .open(dir).map_err(|e|io_error("open-directory",e))?;
        let s=Self{dir:d,owner};
        s.check_directory()?;
        Ok(s)
    }
    fn check_directory(&self)->Result<(),Error> {
        let m=self.dir.metadata().map_err(|e|io_error("stat-directory",e))?;
        if !m.is_dir() || m.uid()!=self.owner || m.mode()&0o7777!=0o700 || m.nlink()==0 {
            return Err(Error::UnsafeDirectory);
        }
        Ok(())
    }
    fn check_file(&self,m:&Metadata)->Result<(),Error> {
        if !m.is_file() || m.uid()!=self.owner || m.mode()&0o7777!=0o600 || m.nlink()!=1 {
            return Err(Error::UnsafeFile);
        }
        Ok(())
    }
    fn open_at(&self,name:&CStr,flags:libc::c_int,mode:libc::mode_t)->io::Result<File> {
        let fd=unsafe{libc::openat(self.dir.as_raw_fd(),name.as_ptr(),flags,mode as libc::c_uint)};
        if fd<0 {Err(io::Error::last_os_error())}
        else {Ok(unsafe{File::from_raw_fd(fd)})}
    }
    fn unlink_temp(&self,name:&CStr) {
        // Only an internally generated, exclusively created temporary name.
        // Cleanup failure can leave a private stale temp; never delete a
        // different writer's collision or the canonical file.
        let _=unsafe{libc::unlinkat(self.dir.as_raw_fd(),name.as_ptr(),0)};
    }
    fn check_same_open_file(&self,before:&Metadata,after:&Metadata)->Result<(),Error> {
        self.check_file(after)?;
        if before.dev()!=after.dev() || before.ino()!=after.ino() ||
            before.size()!=after.size() ||
            before.mtime()!=after.mtime() || before.mtime_nsec()!=after.mtime_nsec() ||
            before.ctime()!=after.ctime() || before.ctime_nsec()!=after.ctime_nsec() {
            return Err(Error::Conflict);
        }
        Ok(())
    }
    fn read_snapshot(&self)->Result<Option<Snapshot>,Error> {
        self.check_directory()?;
        // O_NOFOLLOW prevents symlink traversal. O_NONBLOCK prevents a
        // malformed FIFO at the fixed name from hanging open. Validate
        // opened descriptor before reading any bytes.
        let mut file=match self.open_at(file_name(),libc::O_RDONLY|libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK,0) {
            Ok(f)=>f,
            Err(e) if e.raw_os_error()==Some(libc::ENOENT)=>return Ok(None),
            Err(e) if e.raw_os_error()==Some(libc::ELOOP)=>return Err(Error::UnsafeFile),
            Err(e)=>return Err(io_error("open-registry",e)),
        };
        let before=file.metadata().map_err(|e|io_error("stat-registry",e))?;
        self.check_file(&before)?;
        if before.size()>MAX_REGISTRY_BYTES as u64 {return Err(Error::TooLarge)}
        let mut bytes=Vec::with_capacity(before.size() as usize);
        (&mut file).take(MAX_REGISTRY_BYTES as u64+1).read_to_end(&mut bytes)
            .map_err(|e|io_error("read-registry",e))?;
        if bytes.len()>MAX_REGISTRY_BYTES {return Err(Error::TooLarge)}
        let after=file.metadata().map_err(|e|io_error("stat-registry-after-read",e))?;
        self.check_same_open_file(&before,&after)?;
        if bytes.len() as u64!=after.size() {return Err(Error::Conflict)}
        Ok(Some(Snapshot{bytes}))
    }
    fn marker_present(&self)->Result<bool,Error> {
        self.check_directory()?;
        let mut file=match self.open_at(marker_name(),libc::O_RDONLY|libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK,0){
            Ok(f)=>f,
            Err(e) if e.raw_os_error()==Some(libc::ENOENT)=>return Ok(false),
            Err(e) if e.raw_os_error()==Some(libc::ELOOP)=>return Err(Error::UnsafeFile),
            Err(e)=>return Err(io_error("open-profile-marker",e)),
        };
        let before=file.metadata().map_err(|e|io_error("stat-profile-marker",e))?;
        self.check_file(&before)?;
        if before.size()!=MARKER_CONTENT.len() as u64{return Err(Error::UnsafeFile)}
        let mut bytes=Vec::with_capacity(MARKER_CONTENT.len()+1);
        (&mut file).take(MARKER_CONTENT.len() as u64+1).read_to_end(&mut bytes)
            .map_err(|e|io_error("read-profile-marker",e))?;
        let after=file.metadata().map_err(|e|io_error("stat-profile-marker-after-read",e))?;
        self.check_same_open_file(&before,&after)?;
        if bytes.as_slice()!=MARKER_CONTENT{return Err(Error::UnsafeFile)}
        Ok(true)
    }
    // Only after an exact, validated registry was durably published/loaded.
    // Backfill old valid registries on startup, and repair a missing sentinel
    // while the current exact registry still exists. Invalid marker content
    // is never overwritten; it is an explicit fail-closed condition.
    pub fn ensure_initialized(&self,snapshot:&Snapshot)->Result<(),Error>{
        if self.marker_present()?{
            // A previous marker rename may have returned an uncertain
            // directory fsync. Require a durable sentinel before proceeding.
            return self.dir.sync_all().map_err(|e|io_error("fsync-profile-marker-directory",e))
        }
        let already=self.read_snapshot()?.ok_or(Error::MissingInitializedRegistry)?;
        if already.bytes!=snapshot.bytes{return Err(Error::Conflict)}
        let (mut file,temp)=self.new_temp()?;
        let mut renamed=false;
        let result=(||{
            file.set_permissions(Permissions::from_mode(0o600)).map_err(|e|io_error("chmod-profile-marker",e))?;
            self.check_file(&file.metadata().map_err(|e|io_error("stat-profile-marker-temp",e))?)?;
            file.write_all(MARKER_CONTENT).map_err(|e|io_error("write-profile-marker",e))?;
            file.sync_all().map_err(|e|io_error("fsync-profile-marker",e))?;
            let staged=file.metadata().map_err(|e|io_error("stat-synced-profile-marker",e))?;
            self.check_file(&staged)?;
            if staged.size()!=MARKER_CONTENT.len() as u64{return Err(Error::Conflict)}
            let reopened=self.open_at(&temp,libc::O_RDONLY|libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK,0)
                .map_err(|e|io_error("open-staged-profile-marker",e))?;
            self.check_same_open_file(&staged,&reopened.metadata().map_err(|e|io_error("stat-staged-profile-marker",e))?)?;
            // Same cooperating writer admission as registry CAS. Do not
            // replace an existing unexpected marker or unrelated registry.
            let current=self.read_snapshot()?.ok_or(Error::MissingInitializedRegistry)?;
            if current.bytes!=snapshot.bytes{return Err(Error::Conflict)}
            if self.marker_present()?{return self.dir.sync_all().map_err(|e|io_error("fsync-profile-marker-directory",e))}
            let rc=unsafe{libc::renameat(self.dir.as_raw_fd(),temp.as_ptr(),self.dir.as_raw_fd(),marker_name().as_ptr())};
            if rc!=0{return Err(io_error("rename-profile-marker",io::Error::last_os_error()))}
            renamed=true;
            // A failed fsync does not roll back the already published marker;
            // startup/mutation stops and a later retry can validate it.
            self.dir.sync_all().map_err(|e|io_error("fsync-profile-marker-directory",e))
        })();
        if !renamed{self.unlink_temp(&temp)}
        result
    }
    // Inject the real strict duplicate-key parser (ipc_v1::parse). It must
    // reject duplicate keys recursively; plain serde_json::from_slice isn't
    // an adequate production parser here. The parser sees at most 1MiB.
    pub fn load<E>(
        &self,
        parse:&impl Fn(&[u8])->Result<Value,E>,
        validate:&impl Fn(&Value)->Option<Value>,
    )->Result<Option<Loaded>,Error> {
        let initialized=self.marker_present()?;
        let Some(snapshot)=self.read_snapshot()? else {
            return if initialized{Err(Error::MissingInitializedRegistry)}else{Ok(None)}
        };
        let value=parse(&snapshot.bytes).map_err(|_|Error::Parse)?;
        let registry=Registry::from_value(&value,validate).map_err(Error::InvalidRegistry)?;
        Ok(Some(Loaded{registry,snapshot}))
    }
    fn verify_expected(&self,expected:&Expected)->Result<(),Error> {
        let initialized=self.marker_present()?;
        let current=self.read_snapshot()?;
        if initialized&&current.is_none(){return Err(Error::MissingInitializedRegistry)}
        match (expected,current) {
            (Expected::Missing,None)=>Ok(()),
            (Expected::Present(old),Some(current)) if old.bytes==current.bytes=>Ok(()),
            _=>Err(Error::Conflict),
        }
    }
    pub fn stage<'s>(&'s self,expected:Expected,registry:&Registry)->Result<Staged<'s>,Error> {
        self.stage_inner(expected,registry,|file,bytes|file.write_all(bytes))
    }
    // Separate write callback permits deterministic test injection of partial
    // write failures. Production always uses ordinary write_all.
    fn stage_inner<'s>(
        &'s self,
        expected:Expected,
        registry:&Registry,
        write:impl FnOnce(&mut File,&[u8])->io::Result<()>,
    )->Result<Staged<'s>,Error> {
        self.verify_expected(&expected)?;
        let bytes=serde_json::to_vec(&registry.to_value()).map_err(|_|Error::Parse)?;
        if bytes.len()>MAX_REGISTRY_BYTES {return Err(Error::TooLarge)}
        let (mut file,temp)=self.new_temp()?;
        // RAII guard owns cleanup from this point, also for chmod/write/fsync
        // errors. Only rename success disarms it.
        let mut staged=Staged{store:self,temp:Some(temp),expected,new:Snapshot{bytes},temp_meta:None};
        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(|e|io_error("chmod-temp",e))?;
        self.check_file(&file.metadata().map_err(|e|io_error("stat-temp",e))?)?;
        write(&mut file,&staged.new.bytes).map_err(|e|io_error("write-temp",e))?;
        file.sync_all().map_err(|e|io_error("fsync-temp",e))?;
        let m=file.metadata().map_err(|e|io_error("stat-synced-temp",e))?;
        self.check_file(&m)?;
        if m.size()!=staged.new.bytes.len() as u64 {return Err(Error::Conflict)}
        staged.temp_meta=Some(m);
        Ok(staged)
    }
    fn new_temp(&self)->Result<(File,CString),Error> {
        self.check_directory()?;
        for _ in 0..TEMP_ATTEMPTS {
            let seq=TEMP_SEQ.fetch_add(1,Ordering::Relaxed);
            let name=CString::new(format!(".profiles-v1.json.{}.{}.new",std::process::id(),seq))
                .expect("numeric temp name");
            match self.open_at(&name,libc::O_WRONLY|libc::O_CREAT|libc::O_EXCL|libc::O_NOFOLLOW|libc::O_CLOEXEC,0o600) {
                Ok(file)=>return Ok((file,name)),
                Err(e) if e.raw_os_error()==Some(libc::EEXIST)=>continue,
                Err(e)=>return Err(io_error("create-temp",e)),
            }
        }
        Err(io_error("create-temp",io::Error::new(io::ErrorKind::AlreadyExists,"temporary registry name limit")))
    }
}

pub struct Staged<'s> {
    store:&'s Store,
    temp:Option<CString>,
    expected:Expected,
    new:Snapshot,
    temp_meta:Option<Metadata>,
}
impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if let Some(temp)=self.temp.take() {self.store.unlink_temp(&temp);}
    }
}
impl Staged<'_> {
    // Must be called only while holding existing writer admission plus the
    // necessary worker-state locks. Any Err is strictly PRE-rename. No fallible
    // lookup/read after a successful rename. CommitOutcome always identifies
    // the new bytes that must be reflected in memory.
    pub fn commit(self)->Result<CommitOutcome,Error> {
        self.commit_inner(||Ok(()),|dir|dir.sync_all())
    }
    fn commit_inner(
        mut self,
        before_rename:impl FnOnce()->io::Result<()>,
        dir_sync:impl FnOnce(&File)->io::Result<()>,
    )->Result<CommitOutcome,Error> {
        self.store.verify_expected(&self.expected)?;
        let name=self.temp.as_ref().expect("staged temp");
        before_rename().map_err(|e|io_error("before-rename",e))?;
        // Re-open the staged name without following a link and check that
        // it still refers to the file actually written and synced. A
        // noncooperating root can always race pathname syscalls, therefore
        // this check supplements rather than replaces writer admission.
        let temp=match self.store.open_at(name,libc::O_RDONLY|libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK,0) {
            Ok(f)=>f,
            Err(e) if e.raw_os_error()==Some(libc::ELOOP)=>return Err(Error::UnsafeFile),
            Err(e)=>return Err(io_error("open-staged-temp",e)),
        };
        let actual=temp.metadata().map_err(|e|io_error("stat-staged-temp",e))?;
        self.store.check_same_open_file(self.temp_meta.as_ref().expect("synced temp metadata"),&actual)?;
        // This single rename is the commit point. Root-owned private dir and
        // exclusive cooperating writer admission are required to close the
        // check/rename race. Do not invoke external commands while locked.
        let result=unsafe{libc::renameat(self.store.dir.as_raw_fd(),name.as_ptr(),
            self.store.dir.as_raw_fd(),file_name().as_ptr())};
        if result!=0 {return Err(io_error("rename",io::Error::last_os_error()))}
        self.temp=None;
        let snapshot=Snapshot{bytes:std::mem::take(&mut self.new.bytes)};
        match dir_sync(&self.store.dir) {
            Ok(())=>Ok(CommitOutcome::Durable(snapshot)),
            Err(source)=>Ok(CommitOutcome::DurabilityUncertain{snapshot,source}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::profile_registry::{Operation,Templates,BALANCED_ID};
    use std::{fs,path::PathBuf,os::unix::{fs::{DirBuilderExt,symlink},ffi::OsStrExt}};

    struct Lab(PathBuf);
    impl Lab {
        fn new()->Self {
            let base=std::env::temp_dir();
            for _ in 0..TEMP_ATTEMPTS {
                let seq=TEMP_SEQ.fetch_add(1,Ordering::Relaxed);
                let d=base.join(format!("sbtv-profile-storage-{}-{seq}",std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(())=>return Self(d),
                    Err(e) if e.kind()==io::ErrorKind::AlreadyExists=>continue,
                    Err(e)=>panic!("create test dir: {e}"),
                }
            }
            panic!("temp directory collisions");
        }
        fn store(&self)->Store {Store::open_owned(&self.0,unsafe{libc::geteuid()}).unwrap()}
        fn canonical(&self)->PathBuf {self.0.join("profiles-v1.json")}
        fn temps(&self)->usize {fs::read_dir(&self.0).unwrap().filter_map(Result::ok)
            .filter(|f|f.file_name().to_string_lossy().starts_with(".profiles-v1.json.")).count()}
    }
    impl Drop for Lab {fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
    fn policy(mode:&str)->Value {serde_json::json!({"mode":mode})}
    fn validator(v:&Value)->Option<Value>{
        if v.as_object()?.len()!=1 {return None;}
        let m=v["mode"].as_str()?;
        ["normal","aggressive","monitor"].contains(&m).then(||policy(m))
    }
    // Fixture parser accepts normal well-formed values only here. Separate
    // test injects a strict-parser rejection; real Core adapter must use
    // ipc_v1::parse, whose own duplicate-field tests are authoritative.
    fn parse(bytes:&[u8])->Result<Value,serde_json::Error>{serde_json::from_slice(bytes)}
    fn fresh()->Registry{Registry::bootstrap(Templates{
        balanced:policy("normal"),aggressive:policy("aggressive"),monitor_only:policy("monitor"),
    },vec![],&validator).unwrap()}
    fn next(r:&Registry)->Registry{
        r.plan(r.revision(),Operation::Update{id:BALANCED_ID.into(),name:"Evening".into(),policy:policy("aggressive")},&validator).unwrap().next
    }
    fn durable(o:CommitOutcome)->Snapshot{
        match o{CommitOutcome::Durable(s)=>s,_=>panic!("unexpected durability uncertainty in fixture")}
    }
    fn initial(store:&Store,r:&Registry)->Snapshot{
        durable(store.stage(Expected::Missing,r).unwrap().commit().unwrap())
    }
    fn injected()->io::Error {io::Error::new(io::ErrorKind::Other,"injected fixture fault")}
    fn write_private(path:&Path,bytes:&[u8]){
        fs::write(path,bytes).unwrap();
        fs::set_permissions(path,Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn fixed_file_bootstrap_load_and_compare_and_swap() {
        let lab=Lab::new();let store=lab.store();let r=fresh();
        assert!(store.load(&parse,&validator).unwrap().is_none());
        let s=initial(&store,&r);
        assert_eq!(fs::metadata(lab.canonical()).unwrap().mode()&0o7777,0o600);
        assert_eq!(store.load(&parse,&validator).unwrap().unwrap().registry,r);
        assert!(matches!(store.stage(Expected::Missing,&r),Err(Error::Conflict)));
        let n=next(&r);
        let new=durable(store.stage(Expected::Present(s.clone()),&n).unwrap().commit().unwrap());
        assert_eq!(store.load(&parse,&validator).unwrap().unwrap().registry,n);
        assert!(matches!(store.stage(Expected::Present(s),&r),Err(Error::Conflict)));
        assert_eq!(new.bytes,fs::read(lab.canonical()).unwrap());
        assert_eq!(lab.temps(),0);
    }

    #[test]
    fn initialized_marker_blocks_reseed_after_registry_loss_and_backfills_valid_legacy_registry(){
        let lab=Lab::new();let store=lab.store();let r=fresh();let marker=lab.0.join("profiles-v1.seeded");
        assert!(store.load(&parse,&validator).unwrap().is_none());
        let old=initial(&store,&r);
        assert!(!marker.exists()); // simulated previous release, before sentinel
        store.ensure_initialized(&old).unwrap();
        assert_eq!(fs::read(&marker).unwrap().as_slice(),MARKER_CONTENT);
        assert_eq!(fs::metadata(&marker).unwrap().mode()&0o7777,0o600);
        assert_eq!(store.load(&parse,&validator).unwrap().unwrap().registry,r);
        // Existing exact registry permits idempotent recreation of a lost sentinel.
        fs::remove_file(&marker).unwrap();store.ensure_initialized(&old).unwrap();
        fs::remove_file(lab.canonical()).unwrap();
        assert!(matches!(store.load(&parse,&validator),Err(Error::MissingInitializedRegistry)));
        assert!(matches!(store.stage(Expected::Missing,&r),Err(Error::MissingInitializedRegistry)));
        assert!(!lab.canonical().exists());
        assert_eq!(fs::read(&marker).unwrap().as_slice(),MARKER_CONTENT);
        assert_eq!(lab.temps(),0);
    }
    #[test]
    fn malformed_or_symlink_marker_never_reseed_or_replace(){
        let lab=Lab::new();let store=lab.store();let r=fresh();let marker=lab.0.join("profiles-v1.seeded");
        write_private(&marker,b"bad");
        assert!(matches!(store.load(&parse,&validator),Err(Error::UnsafeFile)));
        assert!(matches!(store.stage(Expected::Missing,&r),Err(Error::UnsafeFile)));
        assert_eq!(fs::read(&marker).unwrap().as_slice(),b"bad");
        fs::remove_file(&marker).unwrap();
        let other=lab.0.join("other");write_private(&other,MARKER_CONTENT);symlink(&other,&marker).unwrap();
        assert!(matches!(store.load(&parse,&validator),Err(Error::UnsafeFile)));
        assert!(matches!(store.stage(Expected::Missing,&r),Err(Error::UnsafeFile)));
        assert!(!lab.canonical().exists());
        assert_eq!(fs::read(&other).unwrap().as_slice(),MARKER_CONTENT);
    }

    #[test]
    fn precommit_fault_partial_write_and_stale_stage_keep_prior_bytes() {
        let lab=Lab::new();let store=lab.store();let r=fresh();let old=initial(&store,&r);
        let n=next(&r);
        assert!(matches!(store.stage_inner(Expected::Present(old.clone()),&n,|file,bytes|{
            file.write_all(&bytes[..8])?;Err(injected())
        }),Err(Error::Io{phase:"write-temp",..})));
        assert_eq!(fs::read(lab.canonical()).unwrap(),old.bytes);
        assert_eq!(lab.temps(),0);
        let stage=store.stage(Expected::Present(old.clone()),&n).unwrap();
        assert_eq!(lab.temps(),1);
        assert!(matches!(stage.commit_inner(||Err(injected()),|d|d.sync_all()),
            Err(Error::Io{phase:"before-rename",..})));
        assert_eq!(fs::read(lab.canonical()).unwrap(),old.bytes);
        assert_eq!(lab.temps(),0);
        // A stale caller cannot replace a successful newer commit.
        let stale=store.stage(Expected::Present(old.clone()),&n).unwrap();
        let current=durable(store.stage(Expected::Present(old),&n).unwrap().commit().unwrap());
        assert!(matches!(stale.commit(),Err(Error::Conflict)));
        assert_eq!(fs::read(lab.canonical()).unwrap(),current.bytes);
        assert_eq!(lab.temps(),0);
        // Cancellation/drop without commit is also safe.
        let stage=store.stage(Expected::Present(current.clone()),&r).unwrap();
        drop(stage);
        assert_eq!(fs::read(lab.canonical()).unwrap(),current.bytes);
        assert_eq!(lab.temps(),0);
    }

    #[test]
    fn staged_path_substitution_is_precommit_failure() {
        let lab=Lab::new();let store=lab.store();let r=fresh();let old=initial(&store,&r);
        let staged=store.stage(Expected::Present(old.clone()),&next(&r)).unwrap();
        let path=lab.0.join(std::ffi::OsStr::from_bytes(staged.temp.as_ref().unwrap().to_bytes()));
        fs::remove_file(&path).unwrap();
        let other=lab.0.join("other");
        write_private(&other,b"unchanged");
        symlink(&other,&path).unwrap();
        assert!(matches!(staged.commit(),Err(Error::UnsafeFile)));
        assert_eq!(fs::read(lab.canonical()).unwrap(),old.bytes);
        assert_eq!(fs::read(&other).unwrap().as_slice(),b"unchanged");
    }

    #[test]
    fn directory_sync_failure_is_postcommit_uncertainty_not_rollback() {
        let lab=Lab::new();let store=lab.store();let r=fresh();let old=initial(&store,&r);
        let n=next(&r);
        let result=store.stage(Expected::Present(old.clone()),&n).unwrap()
            .commit_inner(||Ok(()),|_|Err(injected())).unwrap();
        let snapshot=match result {CommitOutcome::DurabilityUncertain{snapshot,..}=>snapshot,_=>panic!("expected uncertainty")};
        assert_ne!(snapshot.bytes,old.bytes);
        assert_eq!(fs::read(lab.canonical()).unwrap(),snapshot.bytes);
        assert_eq!(store.load(&parse,&validator).unwrap().unwrap().registry,n);
        assert!(matches!(store.stage(Expected::Present(old),&r),Err(Error::Conflict)));
        assert_eq!(lab.temps(),0);
    }

    #[test]
    fn corrupt_existing_file_and_strict_parser_rejection_are_not_absence() {
        let lab=Lab::new();let store=lab.store();
        write_private(&lab.canonical(),b"{broken");
        assert!(matches!(store.load(&parse,&validator),Err(Error::Parse)));
        assert!(matches!(store.stage(Expected::Missing,&fresh()),Err(Error::Conflict)));
        assert_eq!(fs::read(lab.canonical()).unwrap().as_slice(),b"{broken");
        write_private(&lab.canonical(),b"{\"schema\":1}");
        assert!(matches!(store.load(&parse,&validator),Err(Error::InvalidRegistry(_))));
        assert_eq!(fs::read(lab.canonical()).unwrap().as_slice(),b"{\"schema\":1}");
        let duplicate=b"{\"schema\":1,\"schema\":1}";
        write_private(&lab.canonical(),duplicate);
        // Explicit delegation to a rejecting parser. The production parser's
        // own recursive duplicate-key validation tests remain separate.
        assert!(matches!(store.load(&|bytes:&[u8]|{
            assert_eq!(bytes,duplicate);Err::<Value,_>(())
        },&validator),Err(Error::Parse)));
        assert_eq!(fs::read(lab.canonical()).unwrap().as_slice(),duplicate);
        assert!(matches!(store.stage(Expected::Missing,&fresh()),Err(Error::Conflict)));
    }

    #[test]
    fn symlink_hardlink_permissions_and_size_rejected() {
        let lab=Lab::new();let store=lab.store();
        let other=lab.0.join("other");
        write_private(&other,b"unchanged");
        symlink(&other,lab.canonical()).unwrap();
        assert!(matches!(store.load(&parse,&validator),Err(Error::UnsafeFile)));
        assert!(matches!(store.stage(Expected::Missing,&fresh()),Err(Error::UnsafeFile)));
        assert_eq!(fs::read(&other).unwrap().as_slice(),b"unchanged");
        fs::remove_file(lab.canonical()).unwrap();
        fs::hard_link(&other,lab.canonical()).unwrap();
        assert!(matches!(store.load(&parse,&validator),Err(Error::UnsafeFile)));
        fs::remove_file(lab.canonical()).unwrap();
        write_private(&lab.canonical(),b"{}");
        fs::set_permissions(lab.canonical(),Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(store.load(&parse,&validator),Err(Error::UnsafeFile)));
        write_private(&lab.canonical(),&vec![b'x';MAX_REGISTRY_BYTES+1]);
        assert!(matches!(store.load(&parse,&validator),Err(Error::TooLarge)));
        fs::set_permissions(&lab.0,Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(store.load(&parse,&validator),Err(Error::UnsafeDirectory)));
        fs::set_permissions(&lab.0,Permissions::from_mode(0o700)).unwrap();
        let alias=lab.0.join("directory-link");symlink(&lab.0,&alias).unwrap();
        assert!(Store::open_owned(&alias,unsafe{libc::geteuid()}).is_err());
    }
}
