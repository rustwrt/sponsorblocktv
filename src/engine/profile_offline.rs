// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure bounded private profile planner for the stopped-service backup adapter.
//! No filesystem/network access, no worker mutations, no RPC permissions.
//! The caller is responsible for the lifecycle lock and journaled commit.
use super::{ipc_v1,profile_policy,profile_registry::{self,Registry,Change}};
use serde_json::{json,Value};
use std::{collections::BTreeSet,io::{self,Read,Write}};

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
fn revision(raw:&str)->PlanResult<u64>{
    let v=raw.parse::<u64>().map_err(|_|"INVALID_ARGUMENT")?;
    if v.to_string()!=raw{return Err("INVALID_ARGUMENT")} Ok(v)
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
fn result(c:Change)->PlanResult<Value>{
    let payload=serde_json::to_string(&c.next.to_value()).map_err(|_|"INTERNAL")?;
    if payload.len()>profile_registry::MAX_REGISTRY_BYTES{return Err("REGISTRY_SIZE_LIMIT")}
    Ok(json!({"status":"ready","changed":c.changed,"revision":c.next.revision().to_string(),
        "registry":payload,"changed_tvs":c.changed_tvs,"behavior_changed":c.behavior_changed}))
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
        "legacy"=>{
            if !keys(v,&["op","devices"]){return Err("INVALID_ARGUMENT")}
            let rows=v["devices"].as_array().ok_or("INVALID_ARGUMENT")?;
            if rows.len()>profile_registry::MAX_TVS{return Err("TV_LIMIT")}
            let mut tvs=Vec::new();
            for row in rows{
                if !keys(row,&["id","policy"]){return Err("INVALID_ARGUMENT")}
                let policy=&row["policy"];
                let custom=profile_policy::from_effective(policy).ok_or("INVALID_REGISTRY")?;
                let statistics=match policy["statistics"].as_str(){Some("1")=>true,Some("0")=>false,_=>return Err("INVALID_REGISTRY")};
                tvs.push(json!({"id":text(row,"id")?,"selected":null,"custom":custom,"statistics":statistics}));
            }
            let r=Registry::from_value(&json!({"schema":1,"templates_seeded":true,"revision":0,"profiles":[],"tvs":tvs}),&profile_policy::normalize).map_err(code)?;
            Ok(json!({"status":"ready","registry":r.to_value().to_string(),"revision":"0","tv_ids":r.tv_ids().collect::<Vec<_>>() }))
        }
        "restore"=>{
            if !keys(v,&["op","current","saved","matched","include_unassigned","expected_revision"]){return Err("INVALID_ARGUMENT")}
            let current=registry(text(v,"current")?)?;
            let saved=registry(text(v,"saved")?)?;
            let expected=revision(text(v,"expected_revision")?)?;
            let ids=v["matched"].as_array().ok_or("INVALID_ARGUMENT")?;
            if ids.len()>profile_registry::MAX_TVS{return Err("TV_LIMIT")}
            let mut matched=BTreeSet::new();
            for id in ids{if !matched.insert(id.as_str().ok_or("INVALID_ARGUMENT")?.to_owned()){return Err("DUPLICATE_ID")}}
            let all=v["include_unassigned"].as_bool().ok_or("INVALID_ARGUMENT")?;
            result(current.plan_restore(expected,&saved,&matched,all,&profile_policy::normalize).map_err(code)?)
        }
        "repair"=>{
            if !keys(v,&["op","current","source","target","genesis_effective","genesis_statistics","expected_revision"]){return Err("INVALID_ARGUMENT")}
            let current=registry(text(v,"current")?)?;
            let expected=revision(text(v,"expected_revision")?)?;
            let stats=v["genesis_statistics"].as_bool().ok_or("INVALID_ARGUMENT")?;
            let genesis=profile_policy::from_effective(&v["genesis_effective"]).ok_or("INVALID_REGISTRY")?;
            result(current.plan_repair_copy(expected,text(v,"source")?,text(v,"target")?,&genesis,stats,&profile_policy::normalize).map_err(code)?)
        }
        _=>Err("INVALID_ARGUMENT")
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
