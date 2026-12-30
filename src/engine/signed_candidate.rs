// SPDX-License-Identifier: GPL-3.0-or-later
//! Signed candidate validation shared by the future handoff path.
//! No execution, process replacement, or upgrade RPC is provided here.
#![allow(dead_code)] // Trial branch: activation is intentionally not exposed.
use super::{ipc_v1, Result};
use openssl::{base64, pkey::{Id, PKey}, sha, sign::Verifier};
use serde_json::Value;
use std::{fs::{self,File,OpenOptions},io::{Read,Seek,SeekFrom},os::unix::fs::{MetadataExt,OpenOptionsExt},path::Path,time::{SystemTime,UNIX_EPOCH}};

#[cfg(not(feature="handoff-vm-test"))]
const ROOT: &str = "/usr/lib/sponsorblocktv-core";
#[cfg(feature="handoff-vm-test")]
const ROOT: &str = "/tmp/sbtv-r13-handoff-lab/core";
#[cfg(not(feature="handoff-vm-test"))]
const PIN: &str = include_str!("../../ci/core-release.pub");
#[cfg(feature="handoff-vm-test")]
const PIN: &str = include_str!("../../ci/vm-test.pub");
const MATRIX: &str = include_str!("../../ci/matrix.json");
const MAX_MANIFEST: usize = 524288;
const MAX_BIN: u64 = 64 * 1024 * 1024;
const MAX_AGE: u64 = 604800;
const ROLES: [&str;3] = ["sponsorblocktv-engine","sponsorblocktvctl","sponsorblocktv-cast-bridge"];

fn hex(s:&str,n:usize)->bool {s.len()==n && s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
fn digest(bytes:&[u8])->String {sha::sha256(bytes).iter().map(|b|format!("{b:02x}")).collect()}
fn version(s:&str)->Option<[u32;3]> {
    let mut it=s.split('.');
    let mut out=[0;3];
    for part in &mut out {
        let x=it.next()?;
        if x.is_empty()||x.len()>6||!x.bytes().all(|b|b.is_ascii_digit())||x.len()>1&&x.starts_with('0'){return None;}
        *part=x.parse().ok()?;
    }
    if it.next().is_some(){return None;}
    Some(out)
}
fn raw_usign(text:&str,n:usize)->Result<Vec<u8>> {
    let mut rows=text.lines();
    if !rows.next().is_some_and(|s|s.starts_with("untrusted comment:")) {return Err("invalid signature framing".into());}
    let encoded=rows.next().ok_or("signature payload missing")?;
    if rows.next().is_some()||encoded.len()>128{return Err("invalid signature framing".into());}
    let raw=base64::decode_block(encoded)?;
    if raw.len()!=n || &raw[..2]!=b"Ed" || base64::encode_block(&raw)!=encoded{return Err("invalid Ed25519 encoding".into());}
    Ok(raw)
}
fn verify_signature(manifest:&[u8],signature:&str,pin:&str)->Result<()> {
    if manifest.is_empty()||manifest.len()>MAX_MANIFEST||signature.len()>1024{return Err("candidate metadata size".into());}
    let key=raw_usign(pin,42)?;
    let sig=raw_usign(signature,74)?;
    if sig[..10]!=key[..10]{return Err("candidate signing key mismatch".into());}
    let public=PKey::public_key_from_raw_bytes(&key[10..],Id::ED25519)?;
    let mut verifier=Verifier::new_without_digest(&public)?;
    if !verifier.verify_oneshot(&sig[10..],manifest)?{return Err("candidate signature invalid".into());}
    Ok(())
}
#[derive(Debug,PartialEq,Eq)]
pub(super) struct Identity {
    pub(super) manifest:String,
    pub(super) engine:String,
    pub(super) size:u64,
    pub(super) version:String,
    pub(super) revision:u32,
    pub(super) source:String,
    pub(super) sequence:u64
}
fn manifest_identity(bytes:&[u8],sig:&str,pin:&str,arch:&str,expected_id:&str,expected_seq:u64,now:u64,
                     running_version:&str,running_revision:u32,lab:bool)->Result<Identity> {
    verify_signature(bytes,sig,pin)?;
    if !hex(expected_id,64)||digest(bytes)!=expected_id||expected_seq==0{return Err("candidate manifest identity".into());}
    let doc=ipc_v1::parse(bytes)?;
    fn text(v:&Value)->&str {v.as_str().unwrap_or("")}
    let ver=doc["core_version"].as_str().ok_or("candidate version")?;
    let rev=doc["build_revision"].as_u64().and_then(|v|u32::try_from(v).ok()).filter(|v|*v>0).ok_or("candidate revision")?;
    let new=(version(ver).ok_or("invalid candidate version")?,rev);
    let old=(version(running_version).ok_or("invalid running version")?,running_revision);
    let issued=doc["issued_at"].as_u64().ok_or("candidate issue date")?;
    let expires=doc["expires_at"].as_u64().ok_or("candidate expiry")?;
    let seq=doc["sequence"].as_u64().ok_or("candidate sequence")?;
    let source=doc["source_sha"].as_str().filter(|s|hex(s,40)).ok_or("candidate source")?;
    let targets=doc["targets"].as_object().ok_or("candidate architecture map")?;
    // No runtime input chooses this mode. Only an explicitly compiled,
    // non-release x86 fixture can use the vm-test manifest namespace.
    let channel=if lab{"vm-test"}else{"stable"};
    let count=if lab{1}else{35};
    if doc["schema"]!=2 || doc["channel"]!=channel || doc["release_tag"]!=channel ||
       doc["repository"]!="rustwrt/sponsorblocktv-core" || doc["protocol_api"]!=1 ||
       doc["arch_count"]!=count || doc["binary_count"]!=count*3 || targets.len()!=count as usize ||
       (lab && (doc["test_only"]!=true || arch!="x86_64" || running_revision!=101 || rev!=102)) ||
       (!lab && doc["test_only"]==true) ||
       doc["unsupported_arches"].as_array().is_none_or(|a|!a.is_empty()) ||
       now<1577836800 || issued>now.saturating_add(300) || expires<=now ||
       expires<=issued || expires-issued>MAX_AGE || seq!=expected_seq ||
       new<=old || arch.is_empty() || arch.len()>40 ||
       !arch.bytes().all(|b|b.is_ascii_alphanumeric()||b"_.-".contains(&b)) {
        return Err("candidate incompatible or stale".into());
    }
    let matrix:Value=serde_json::from_str(MATRIX)?;
    for row in matrix["targets"].as_array().ok_or("missing embedded architecture set")? {
        let a=row["arch"].as_str().ok_or("invalid embedded architecture")?;
        if lab && a!=arch{continue;}
        let target=targets.get(a).ok_or("candidate architecture set incomplete")?;
        let bins=target["binaries"].as_object().ok_or("candidate binary table")?;
        let name=format!("sponsorblocktv-core_{ver}-r{rev}_{a}.tar.gz");
        if target["archive"]["name"]!=name || !hex(text(&target["archive"]["sha256"]),64) ||
           target["archive"]["size"].as_u64().is_none_or(|n|n==0||n>3*MAX_BIN) || bins.len()!=3 ||
           ROLES.iter().any(|b| !bins.contains_key(*b) || !hex(text(&bins[*b]["sha256"]),64) ||
                             bins[*b]["size"].as_u64().is_none_or(|n|n==0||n>MAX_BIN)) {
            return Err("invalid candidate role metadata".into());
        }
    }
    let target=targets.get(arch).ok_or("candidate architecture absent")?;
    let engine=&target["binaries"]["sponsorblocktv-engine"];
    Ok(Identity{manifest:expected_id.into(),engine:text(&engine["sha256"]).into(),
        size:engine["size"].as_u64().ok_or("candidate engine size")?,version:ver.into(),revision:rev,source:source.into(),sequence:seq})
}
fn nofollow_file(path:&Path,mode:u32)->Result<File> {
    let f=OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_CLOEXEC|libc::O_NONBLOCK).open(path)?;
    let m=f.metadata()?;
    if !m.is_file()||m.uid()!=0||m.mode()&0o7777!=mode{return Err("candidate file not root-owned fixed mode".into());}
    Ok(f)
}
fn private_directory(path:&Path)->Result<()> {
    let m=fs::symlink_metadata(path)?;
    if !m.is_dir()||m.file_type().is_symlink()||m.uid()!=0||m.mode()&0o7777!=0o700{return Err("candidate directory not private".into());}
    Ok(())
}
fn bounded(mut file:File,max:usize)->Result<Vec<u8>> {
    let mut out=Vec::new(); file.by_ref().take(max as u64+1).read_to_end(&mut out)?;
    if out.len()>max{return Err("candidate file too large".into());}
    Ok(out)
}
fn verify_engine(mut f:File,id:&Identity)->Result<File> {
    let m=f.metadata()?;
    if m.len()!=id.size||id.size==0||id.size>MAX_BIN{return Err("candidate engine size mismatch".into());}
    let mut sha=sha::Sha256::new();
    let mut buf=[0;16384];
    let mut count=0;
    loop {
        let n=f.read(&mut buf)?;
        if n==0{break;}
        count+=n as u64;
        if count>id.size{return Err("candidate engine changed".into());}
        sha.update(&buf[..n]);
    }
    let actual:String=sha.finish().iter().map(|b|format!("{b:02x}")).collect();
    if count!=id.size||actual!=id.engine{return Err("candidate engine digest mismatch".into());}
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}
/// Called only from a future manager transaction holding the update lock.
/// Re-check exact signed highwater and fixed-root engine bytes immediately
/// before handing the opened file to the quiescence coordinator.
pub(super) fn verify_staged(candidate_id:&str)->Result<(Identity,File)> {
    // The manifest target must match the running image, never a request parameter.
    let arch=option_env!("SBTV_BUILD_ARCH").ok_or("missing running architecture")?;
    let running_version=rustwrt_cast_core::identity::CORE_VERSION;
    let running_revision=option_env!("SBTV_BUILD_REVISION").and_then(|s|s.parse::<u32>().ok()).ok_or("missing running build revision")?;
    if !hex(candidate_id,64){return Err("candidate id invalid".into());}
    let root=Path::new(ROOT); let releases=root.join("releases"); let dir=releases.join(candidate_id);
    for p in [root,&releases,&dir]{private_directory(p)?;}
    let high=String::from_utf8(bounded(nofollow_file(&root.join("highwater"),0o600)?,256)?)?;
    let fields:Vec<_>=high.split_whitespace().collect();
    if fields.len()!=4||fields[1]!=candidate_id{return Err("candidate highwater mismatch".into());}
    let seq=fields[0].parse::<u64>()?;
    let raw=bounded(nofollow_file(&dir.join("manifest.json"),0o600)?,MAX_MANIFEST)?;
    let signature=String::from_utf8(bounded(nofollow_file(&dir.join("manifest.sig"),0o600)?,1024)?)?;
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let id=manifest_identity(&raw,&signature,PIN,arch,candidate_id,seq,now,running_version,running_revision,cfg!(feature="handoff-vm-test"))?;
    if fields[2]!=id.version||fields[3]!=id.revision.to_string(){return Err("candidate highwater metadata mismatch".into());}
    let f=verify_engine(nofollow_file(&dir.join("sponsorblocktv-engine"),0o755)?,&id)?;
    Ok((id,f))
}
#[cfg(test)]
mod tests {
    use super::*;
    use openssl::sign::Signer;
    use serde_json::json;
    const NOW:u64=1790000000;
    const ARCH:&str="mipsel_24kc";
    fn sign(doc:&[u8],key:&PKey<openssl::pkey::Private>)->(String,String) {
        let mut pubkey=b"Ed01234567".to_vec();
        pubkey.extend(key.raw_public_key().unwrap());
        let mut sig=b"Ed01234567".to_vec();
        sig.extend(Signer::new_without_digest(key).unwrap().sign_oneshot_to_vec(doc).unwrap());
        (format!("untrusted comment: test\n{}\n",base64::encode_block(&sig)),
         format!("untrusted comment: test\n{}\n",base64::encode_block(&pubkey)))
    }
    fn manifest()->Value {
        let role=json!({"sha256":"a".repeat(64),"size":42});
        let mut targets=serde_json::Map::new();
        let matrix:Value=serde_json::from_str(MATRIX).unwrap();
        for row in matrix["targets"].as_array().unwrap(){
            let a=row["arch"].as_str().unwrap();
            targets.insert(a.into(),json!({"binaries":{"sponsorblocktv-engine":role,"sponsorblocktvctl":role,"sponsorblocktv-cast-bridge":role},
                "archive":{"name":format!("sponsorblocktv-core_0.2.0-r5_{a}.tar.gz"),"size":42,"sha256":"b".repeat(64)}}));
        }
        json!({"schema":2,"channel":"stable","release_tag":"stable","repository":"rustwrt/sponsorblocktv-core",
          "protocol_api":1,"arch_count":35,"binary_count":105,"unsupported_arches":[],"core_version":"0.2.0",
          "build_revision":5,"source_sha":"c".repeat(40),"sequence":7,"issued_at":NOW-60,"expires_at":NOW+600,"targets":targets})
    }
    fn checked(v:Value,seq:u64,now:u64)->Result<Identity>{
        let bytes=serde_json::to_vec(&v)?;
        let (sig,key)=sign(&bytes,&PKey::generate_ed25519()?);
        manifest_identity(&bytes,&sig,&key,ARCH,&digest(&bytes),seq,now,"0.2.0",4,false)
    }
    #[test]
    fn signed_candidate_exact_signature_and_metadata() {
        let id=checked(manifest(),7,NOW).unwrap();
        assert_eq!(id.sequence,7); assert_eq!(id.revision,5);assert_eq!(id.engine,"a".repeat(64));
        let bytes=serde_json::to_vec(&manifest()).unwrap(); let key=PKey::generate_ed25519().unwrap();
        let (sig,pin)=sign(&bytes,&key);
        let mut tampered=bytes.clone();tampered.push(b' ');
        assert!(manifest_identity(&tampered,&sig,&pin,ARCH,&digest(&tampered),7,NOW,"0.2.0",4,false).is_err());
        let (_,wrong)=sign(&bytes,&PKey::generate_ed25519().unwrap());
        assert!(verify_signature(&bytes,&sig,&wrong).is_err());
    }
    #[test]
    fn vm_test_manifest_is_separate_and_requires_strict_revision(){
        let mut v=manifest();
        v["channel"]=json!("vm-test");v["release_tag"]=json!("vm-test");v["test_only"]=json!(true);
        v["arch_count"]=json!(1);v["binary_count"]=json!(3);v["build_revision"]=json!(102);
        let mut target=v["targets"]["x86_64"].clone();
        target["archive"]["name"]=json!("sponsorblocktv-core_0.2.0-r102_x86_64.tar.gz");
        v["targets"]=json!({"x86_64":target});
        let bytes=serde_json::to_vec(&v).unwrap();
        let (sig,pin)=sign(&bytes,&PKey::generate_ed25519().unwrap());
        assert!(manifest_identity(&bytes,&sig,&pin,"x86_64",&digest(&bytes),7,NOW,"0.2.0",101,true).is_ok());
        assert!(manifest_identity(&bytes,&sig,&pin,"x86_64",&digest(&bytes),7,NOW,"0.2.0",102,true).is_err());
        assert!(manifest_identity(&bytes,&sig,&pin,"x86_64",&digest(&bytes),7,NOW,"0.2.0",101,false).is_err());
        assert!(manifest_identity(&bytes,&sig,&pin,ARCH,&digest(&bytes),7,NOW,"0.2.0",101,true).is_err());
    }
    #[test]
    fn signed_candidate_rejects_sequence_downgrade_expiry_role_and_arch() {
        assert!(checked(manifest(),8,NOW).is_err());
        assert!(checked(manifest(),7,NOW+601).is_err());
        let mut v=manifest();v["build_revision"]=json!(4);assert!(checked(v,7,NOW).is_err());
        let mut v=manifest();v["targets"][ARCH]["archive"]["name"]=json!("another.tar.gz");assert!(checked(v,7,NOW).is_err());
        let mut v=manifest();v["targets"].as_object_mut().unwrap().remove(ARCH);assert!(checked(v,7,NOW).is_err());
    }
}
