// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only legacy registry inspector for Backend migration.
//! No filesystem/network access, no worker mutations, no RPC permissions.
//! The caller is responsible for the lifecycle lock and journaled commit.
use super::{ipc_v1,profile_policy,profile_registry::{self,Registry}};
use serde_json::{json,Value};
use std::io::{self,Read,Write};

const MAX_INPUT:usize=5*1024*1024+64*1024;
type PlanResult<T>=Result<T,&'static str>;

fn keys(v:&Value,expected:&[&str])->bool{
    v.as_object().is_some_and(|m|m.len()==expected.len()&&expected.iter().all(|k|m.contains_key(*k)))
}
fn text<'a>(v:&'a Value,k:&str)->PlanResult<&'a str>{v.get(k).and_then(Value::as_str).ok_or("INVALID_ARGUMENT")}
fn registry(raw:&str)->PlanResult<Registry>{
    if raw.len()>profile_registry::MAX_REGISTRY_BYTES{return Err("REGISTRY_SIZE_LIMIT")}
    let value=ipc_v1::parse(raw.as_bytes()).map_err(|_|"INVALID_REGISTRY")?;
    Registry::from_value(&value,&profile_policy::normalize).map_err(code)
}
fn code(e:profile_registry::Error)->&'static str{
    use profile_registry::Error::*;
    match e{
        Conflict=>"CONFLICT",InvalidId|InvalidData|InvalidName|InvalidPolicy=>"INVALID_REGISTRY",
        DuplicateId=>"DUPLICATE_ID",DuplicateName=>"DUPLICATE_NAME",NotFound=>"NOT_FOUND",
        ProfileInUse=>"PROFILE_IN_USE_OUTSIDE_BACKUP",ProfileManaged=>"PROFILE_MANAGED",
        ProfileLimit=>"PROFILE_LIMIT",TvLimit=>"TV_LIMIT",PolicySizeLimit=>"POLICY_SIZE_LIMIT",
        RegistrySizeLimit=>"REGISTRY_SIZE_LIMIT",RevisionExhausted=>"REVISION_EXHAUSTED",
    }
}
pub(super) fn execute(v:&Value)->PlanResult<Value>{
    let op=text(v,"op")?;
    match op{
        "inspect"=>{
            if !keys(v,&["op","current"]){return Err("INVALID_ARGUMENT")}
            let current=registry(text(v,"current")?)?;
            // Registry JSON stays an opaque string to preserve u64 precision
            // across ucode JSON parsing, even above 2^53.
            let raw=serde_json::to_string(&current.to_value()).map_err(|_|"INTERNAL")?;
            Ok(json!({"status":"ready","registry":raw,"revision":current.revision().to_string(),
                "tv_ids":current.tv_ids().collect::<Vec<_>>(),"profiles":current.profiles().count()}))
        }
        _=>Err("BACKEND_MANAGED")
    }
}
pub(super) fn run()->super::net::Result<()>{
    let mut bytes=Vec::new();
    io::stdin().lock().take((MAX_INPUT+1) as u64).read_to_end(&mut bytes)?;
    let reply=if bytes.len()>MAX_INPUT{Err("INPUT_LIMIT")}else{
        ipc_v1::parse(&bytes).map_err(|_|"INVALID_ARGUMENT").and_then(|v|execute(&v))
    };
    let value=match reply{Ok(v)=>v,Err(code)=>json!({"status":"rejected","error_code":code})};
    writeln!(io::stdout().lock(),"{}",value)?;
    Ok(())
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn inspect_preserves_full_revision_and_rejects_duplicate_keys(){
        let mut raw=Registry::bootstrap(profile_policy::templates(),vec![],&profile_policy::normalize).unwrap().to_value();
        raw["revision"]=json!(u64::MAX);
        let reply=execute(&json!({"op":"inspect","current":raw.to_string()})).unwrap();
        assert_eq!(reply["revision"],u64::MAX.to_string());
        assert_eq!(ipc_v1::parse(reply["registry"].as_str().unwrap().as_bytes()).unwrap()["revision"],json!(u64::MAX));
        assert_eq!(execute(&json!({"op":"inspect","current":"{\"schema\":1,\"schema\":1}"})),Err("INVALID_REGISTRY"));
        assert_eq!(execute(&json!({"op":"inspect","current":raw.to_string(),"path":"/etc"})),Err("INVALID_ARGUMENT"));
    }
}
