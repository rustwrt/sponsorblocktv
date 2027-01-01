// SPDX-License-Identifier: GPL-3.0-or-later
//! Exclusive Engine-server coordinator for the shared profile registry.
//! Existing daemon/config writer admission is REQUIRED across every call.
//! Workers never acquire multiple state mutexes; this module acquires only
//! affected existing workers in stable TV-ID order. No IPC, debug locks,
//! network, command dispatch or worker callbacks under those locks.
use super::{
    Device,ipc_v1,profile_policy,
    profile_registry::{self,LegacyTv,Operation,Registry},
    profile_storage::{self,CommitOutcome,Expected,Snapshot,Store},
    profile_projection::{self,Desired,Staged},
};
use serde_json::{json,Value};
use std::{
    collections::{BTreeMap,BTreeSet},
    io,
    path::Path,
};

#[derive(Debug)]
pub enum Error {
    // Registry validation/CAS errors (precommit).
    Registry(profile_registry::Error),
    Storage(profile_storage::Error),
    Projection(profile_projection::ProjectionError),
    // Committed configuration and live workers do not match; or state
    // effective policy no longer agrees with registry. Refuse, never
    // silently overwrite out-of-band changes.
    DeviceConflict,
    InvalidDevice,
    PoisonedState,
    NotActive,
    // Register/remove/re-pair require confirmed config lifecycle, not a
    // regular live profile API operation.
    LifecycleRequired,
    // Startup rename succeeded but directory fsync did not; do not launch
    // any workers based on an unconfirmed initial/reconciled publication.
    StartupDurabilityUncertain(io::Error),
}
impl From<profile_registry::Error> for Error {
    fn from(e:profile_registry::Error)->Self{Self::Registry(e)}
}
impl From<profile_storage::Error> for Error {
    fn from(e:profile_storage::Error)->Self{Self::Storage(e)}
}
impl From<profile_projection::ProjectionError> for Error {
    fn from(e:profile_projection::ProjectionError)->Self{Self::Projection(e)}
}

#[derive(Debug)]
pub enum Outcome {
    Unchanged{revision:u64},
    Committed{revision:u64},
    // Registry and every affected live state have already been published.
    // Return UNCONFIRMED externally and refresh; never replay a new mutation
    // blindly, or report success/rollback. Existing request replay retains
    // this same outcome if the IPC response was lost.
    CommittedUnconfirmed{revision:u64,source:io::Error},
}
pub(super) const CUSTOM_UNDO_KEY:&str="_profile_custom_undo";
#[derive(Clone,Copy)]
enum CustomAction { Undo, Reset }
struct CustomGuard {
    tv:String,
    revision:u64,
    action:CustomAction,
    policy:Value,
}

pub struct Runtime {
    store:Store,
    registry:Registry,
    snapshot:Snapshot,
    // Exact IDs from the *committed* configured TV inventory passed by the
    // caller. Canonical records for absent TVs remain retained references;
    // not active workers, not silently pruned.
    active:BTreeSet<String>,
}

fn valid_id(id:&str)->bool {
    id.len()==32 && id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
fn configured_ids(legacy:&[LegacyTv])->Result<BTreeSet<String>,Error>{
    if legacy.len()>profile_registry::MAX_TVS {return Err(profile_registry::Error::TvLimit.into())}
    let mut ids=BTreeSet::new();
    for t in legacy {
        if !valid_id(&t.id){return Err(Error::InvalidDevice)}
        if !ids.insert(t.id.clone()){return Err(Error::DeviceConflict)}
    }
    Ok(ids)
}
fn settings_revision(state:&Value)->Result<u64,Error> {
    let m=state.as_object().ok_or(profile_projection::ProjectionError::InvalidState)?;
    match m.get("_settings_revision") {
        None|Some(Value::Null)=>Ok(0),
        Some(v)=>v.as_u64().ok_or_else(||profile_projection::ProjectionError::InvalidState.into()),
    }
}
fn check_active_registry(active:&BTreeSet<String>,registry:&Registry)->Result<(),Error>{
    if active.iter().any(|id|registry.tv(id).is_none()||registry.effective(id).is_none()){
        Err(Error::DeviceConflict)
    }else{Ok(())}
}
fn finish_startup(outcome:CommitOutcome)->Result<Snapshot,Error>{
    match outcome {
        CommitOutcome::Durable(snapshot)=>Ok(snapshot),
        CommitOutcome::DurabilityUncertain{source,..}=>Err(Error::StartupDurabilityUncertain(source)),
    }
}
impl Runtime {
    // Caller must supply only the actual committed configured TV identities,
    // already strictly resolved from UCI, with complete legacy policies for
    // as-yet-unmigrated TVs. Corrupt canonical data never means absence.
    pub fn open(dir:&Path,legacy:Vec<LegacyTv>)->Result<Self,Error>{
        let store=Store::open(dir)?;
        Self::open_store(store,legacy)
    }
    fn open_store(store:Store,legacy:Vec<LegacyTv>)->Result<Self,Error>{
        let active=configured_ids(&legacy)?;
        let (registry,snapshot)=match store.load(&ipc_v1::parse,&profile_policy::normalize)? {
            None=>{
                let initial=Registry::bootstrap(profile_policy::templates(),legacy,&profile_policy::normalize)?;
                check_active_registry(&active,&initial)?;
                let staged=store.stage(Expected::Missing,&initial)?;
                let snapshot=finish_startup(staged.commit()?)?;
                (initial,snapshot)
            }
            Some(loaded)=>{
                // Existing canonical records win. Only genuinely new IDs
                // import legacy Custom/profiles. Absent records remain in
                // the registry until explicit confirmed removal. All new
                // additions persist together BEFORE any worker can launch.
                let change=loaded.registry.reconcile_configured(&legacy,&profile_policy::normalize)?;
                check_active_registry(&active,&change.next)?;
                if change.changed {
                    let staged=store.stage(Expected::Present(loaded.snapshot),&change.next)?;
                    let snapshot=finish_startup(staged.commit()?)?;
                    (change.next,snapshot)
                } else {
                    (loaded.registry,loaded.snapshot)
                }
            }
        };
        // Durable registry publication precedes initialization evidence.
        // No worker starts until the sentinel is valid and durable.
        store.ensure_initialized(&snapshot)?;
        Ok(Self{store,registry,snapshot,active})
    }

    pub fn revision(&self)->u64{self.registry.revision()}
    pub fn registry(&self)->&Registry{&self.registry}
    pub fn effective(&self,id:&str)->Option<&Value>{self.registry.effective(id)}
    pub fn consent(&self,id:&str)->Option<bool>{self.registry.tv(id).map(|t|t.statistics())}
    pub fn active_ids(&self)->impl Iterator<Item=&str>{self.active.iter().map(String::as_str)}
    pub fn inactive_ids(&self)->impl Iterator<Item=&str>{
        self.registry.tv_ids().filter(move |id|!self.active.contains(*id))
    }
    pub fn active(&self,id:&str)->bool{self.active.contains(id)}

    pub fn revision_token(&self,epoch:&str)->String{format!("{epoch}:{}",self.revision())}
    // Metadata only: bounded for the existing v1 response limit. Attached
    // count includes retained inactive references (still prevents deletion).
    // Expose separate counts so UI can explain that condition.
    pub fn public_list(&self,epoch:&str)->Value{
        let rows=self.registry.profiles().map(|p|{
            let active_count=self.active.iter().filter(|id|
                self.registry.tv(id).and_then(|t|t.selected())==Some(p.id())).count();
            let attached_count=self.registry.attached_count(p.id());
            json!({"id":p.id(),"name":p.name(),"attached_count":attached_count,
                "active_count":active_count,"retained_count":attached_count-active_count})
        }).collect::<Vec<_>>();
        json!({"revision":self.revision_token(epoch),"profiles":rows})
    }
    pub fn public_get(&self,epoch:&str,id:&str)->Result<Value,Error>{
        if !valid_id(id){return Err(profile_registry::Error::InvalidId.into())}
        let p=self.registry.profile(id).ok_or(profile_registry::Error::NotFound)?;
        Ok(json!({"revision":self.revision_token(epoch),"profile":{
            "id":p.id(),"name":p.name(),"policy":p.policy()
        }}))
    }
    // Selection metadata for authoritative active TV settings/assign replies.
    // IPC dispatcher appends its existing public-filtered policies from
    // that active Device state (including local settings); never serialize
    // the raw state or registry's Custom snapshot.
    pub fn public_selection(&self,epoch:&str,tv:&str)->Result<Value,Error>{
        if !valid_id(tv){return Err(profile_registry::Error::InvalidId.into())}
        if !self.active.contains(tv){return Err(Error::NotActive)}
        let t=self.registry.tv(tv).ok_or(Error::DeviceConflict)?;
        let profile_name=match t.selected(){
            None=>None,
            Some(id)=>Some(self.registry.profile(id).ok_or(Error::DeviceConflict)?.name()),
        };
        Ok(json!({"revision":self.revision_token(epoch),"tv_id":tv,
            "profile_id":t.selected(),"profile_name":profile_name}))
    }

    // Startup state projection before worker construction. Merge canonical
    // behavior and server-derived legacy mirrors into already resolved
    // policy, preserve per-TV schedule/other local non-profile fields, and
    // strip old profile snapshots from live state. They are retained on old
    // disk sidecars for migration/support but are not live authority.
    pub fn apply_startup(&self,id:&str,policy:&mut Value)->Result<(),Error>{
        if !self.active.contains(id){return Err(Error::NotActive)}
        let behavior=self.effective(id).ok_or(Error::DeviceConflict)?;
        let statistics=self.consent(id).ok_or(Error::DeviceConflict)?;
        let projected=profile_policy::with_mirrors(behavior).ok_or(profile_projection::ProjectionError::InvalidPolicy)?;
        let m=policy.as_object_mut().ok_or(profile_projection::ProjectionError::InvalidState)?;
        m.extend(projected.as_object().ok_or(profile_projection::ProjectionError::InvalidPolicy)?.clone());
        m.insert("statistics".into(),json!(if statistics{"1"}else{"0"}));
        m.remove("tv_profiles");
        Ok(())
    }

    fn check_operation_scope(&self,operation:&Operation)->Result<(),Error>{
        match operation {
            Operation::Assign{tv,..}|Operation::SetCustom{tv,..}|Operation::SetStatistics{tv,..}=>{
                if !valid_id(tv){return Err(Error::InvalidDevice)}
                if !self.active.contains(tv){return Err(Error::NotActive)}
            }
            Operation::RegisterTv{..}|Operation::RemoveTv{..}=>return Err(Error::LifecycleRequired),
            _=>{},
        }
        Ok(())
    }

    // Inspect immutable identity and preflight revision, one mutex at a time.
    // The actual lock phase rechecks these after disk staging. Match the
    // full active inventory so accidental duplicate/missing/foreign workers
    // cannot masquerade as inactive records. No audio guard on unaffected
    // workers or metadata-only edits.
    fn device_index(&self,devices:&[Device],affected:&BTreeSet<String>)
        ->Result<BTreeMap<String,(usize,Option<u64>)>,Error>{
        if devices.len()!=self.active.len(){return Err(Error::DeviceConflict)}
        let mut map=BTreeMap::new();
        for (i,d) in devices.iter().enumerate(){
            let state=d.state.lock().map_err(|_|Error::PoisonedState)?;
            let id=state["id"].as_str().filter(|id|valid_id(id)).ok_or(Error::InvalidDevice)?;
            if !self.active.contains(id){return Err(Error::DeviceConflict)}
            let rev=if affected.contains(id){Some(settings_revision(&state)?)}else{None};
            if map.insert(id.to_owned(),(i,rev)).is_some(){return Err(Error::DeviceConflict)}
        }
        if map.len()!=self.active.len(){return Err(Error::DeviceConflict)}
        Ok(map)
    }

    // For the old settings.mutate local revision contract, the dispatcher
    // first verifies the process epoch and parses the exact local u64 token,
    // then passes the current registry CAS token plus that local revision.
    // Neither action accepts caller-supplied policy or reverts local consent.
    pub fn undo_custom(&mut self,tv:&str,expected_registry:u64,expected_settings:u64,devices:&[Device])->Result<Outcome,Error>{
        self.custom_action(tv,expected_registry,expected_settings,CustomAction::Undo,devices)
    }
    pub fn reset_custom(&mut self,tv:&str,expected_registry:u64,expected_settings:u64,devices:&[Device])->Result<Outcome,Error>{
        self.custom_action(tv,expected_registry,expected_settings,CustomAction::Reset,devices)
    }
    pub fn custom_undo_available(&self,tv:&str,state:&Value)->bool{
        self.active.contains(tv)&&settings_revision(state).ok().is_some_and(|revision|
            custom_action_policy(&self.registry,tv,revision,state,CustomAction::Undo).is_ok())
    }
    fn custom_action(&mut self,tv:&str,expected_registry:u64,expected_settings:u64,action:CustomAction,devices:&[Device])->Result<Outcome,Error>{
        if expected_registry!=self.registry.revision(){return Err(profile_registry::Error::Conflict.into())}
        if !valid_id(tv){return Err(profile_registry::Error::InvalidId.into())}
        if !self.active.contains(tv){return Err(Error::NotActive)}
        let policy={
            let index=self.device_index(devices,&BTreeSet::from([tv.to_owned()]))?;
            let (i,_)=index.get(tv).copied().ok_or(Error::DeviceConflict)?;
            let state=devices[i].state.lock().map_err(|_|Error::PoisonedState)?;
            custom_action_policy(&self.registry,tv,expected_settings,&state,action)?
        };
        let op=Operation::SetCustom{tv:tv.to_owned(),policy:policy.clone()};
        let guard=CustomGuard{tv:tv.to_owned(),revision:expected_settings,action,policy};
        self.apply_inner(op,expected_registry,devices,Some(guard))
    }

    // All Error variants returned by apply, unlike StartupDurabilityUncertain
    // from open, are PRE-commit. Committed uncertainty is represented only
    // by Outcome, after matching memory is installed.
    pub fn apply(&mut self,operation:Operation,expected:u64,devices:&[Device])->Result<Outcome,Error>{
        self.apply_inner(operation,expected,devices,None)
    }
    fn apply_inner(&mut self,operation:Operation,expected:u64,devices:&[Device],custom_guard:Option<CustomGuard>)->Result<Outcome,Error>{
        if expected!=self.registry.revision(){return Err(profile_registry::Error::Conflict.into())}
        self.check_operation_scope(&operation)?;
        let tv_target=match &operation{
            Operation::Assign{tv,..}|Operation::SetCustom{tv,..}|Operation::SetStatistics{tv,..}=>Some(tv.clone()),
            _=>None,
        };
        let change=self.registry.plan(expected,operation,&profile_policy::normalize)?;
        if !change.changed{
            // Even an unchanged TV assignment must be confirmed against its
            // authoritative live policy before returning an unchanged reply.
            // No audio gate or disk write is needed.
            if let Some(tv)=tv_target {
                let index=self.device_index(devices,&BTreeSet::from([tv.clone()]))?;
                let (i,rev)=index.get(&tv).copied().ok_or(Error::DeviceConflict)?;
                let state=devices[i].state.lock().map_err(|_|Error::PoisonedState)?;
                if state["id"].as_str()!=Some(tv.as_str())||Some(settings_revision(&state)?)!=rev{return Err(Error::DeviceConflict)}
                check_prior_policy(&self.registry,&tv,&state)?;
                if let Some(g)=&custom_guard{verify_custom_guard(&self.registry,&tv,&state,g)?;}
            }
            return Ok(Outcome::Unchanged{revision:self.registry.revision()});
        }
        let affected=change.changed_tvs.intersection(&self.active).cloned().collect::<BTreeSet<_>>();
        if custom_guard.as_ref().is_some_and(|g|!affected.contains(&g.tv)){return Err(Error::DeviceConflict)}
        let index=self.device_index(devices,&affected)?;
        // Serialization, temp creation/write/fsync outside worker locks.
        // Existing writer admission is retained by caller throughout.
        self.store.ensure_initialized(&self.snapshot)?;
        let disk=self.store.stage(Expected::Present(self.snapshot.clone()),&change.next)?;

        // Stable ordering by ID. Hold ALL affected state guards through
        // preflight, single rename and in-memory publication. Other workers
        // hold at most one mutex; no additional lock classes used here.
        let mut locked=Vec::with_capacity(affected.len());
        for id in &affected {
            let (i,rev)=index.get(id).copied().ok_or(Error::DeviceConflict)?;
            let state=devices.get(i).ok_or(Error::DeviceConflict)?.state.lock().map_err(|_|Error::PoisonedState)?;
            if state["id"].as_str()!=Some(id.as_str()){return Err(Error::DeviceConflict)}
            locked.push((id,rev.ok_or(Error::DeviceConflict)?,state));
        }
        let mut staged=Vec::with_capacity(locked.len());
        for (id,revision,state) in &locked {
            let guard=custom_guard.as_ref().filter(|g|g.tv.as_str()==id.as_str());
            if let Some(g)=guard{verify_custom_guard(&self.registry,id,state,g)?;}
            let consume=guard.is_some_and(|g|matches!(g.action,CustomAction::Undo));
            staged.push(stage_device_with_undo(&self.registry,&change.next,id,*revision,state,consume)?);
        }

        // No fallible state work after commit. Storage's Err is strictly
        // pre-rename; post-rename directory fsync failure is a committed
        // uncertainty and MUST still install all the planned values.
        let segment_changed=staged.iter().map(|p|p.segment_changed).collect::<Vec<_>>();
        let outcome=disk.commit()?;
        let (snapshot,uncertain)=match outcome {
            CommitOutcome::Durable(snapshot)=>(snapshot,None),
            CommitOutcome::DurabilityUncertain{snapshot,source}=>(snapshot,Some(source)),
        };
        // Move every staged state first while ALL guards are held. The
        // canonical hook owns the one segment epoch increment; projection
        // preflight checked capacity but deliberately did not increment.
        for ((_,_,state),projection) in locked.iter_mut().zip(staged) {
            **state=projection.next;
        }
        self.registry=change.next;
        self.snapshot=snapshot;
        for ((_,_,state),invalidate) in locked.iter_mut().zip(segment_changed) {
            if invalidate {super::invalidate_segment_policy(&mut **state,super::segment_modes::KEY);}
        }
        drop(locked);
        let revision=self.registry.revision();
        Ok(match uncertain {
            None=>Outcome::Committed{revision},
            Some(source)=>Outcome::CommittedUnconfirmed{revision,source},
        })
    }
}

// Validate the actual locked state's prior canonical behavior and consent.
// A legacy writer that modified behavior outside Registry cannot be silently
// overwritten or hidden by unrelated profile edits. Schedule/other local
// policy fields remain independent and are not part of this comparison.
fn check_prior_policy(old:&Registry,id:&str,state:&Value)->Result<(),Error>{
    let expected=old.effective(id).ok_or(Error::DeviceConflict)?;
    let current=profile_policy::from_effective(&state["policy_overrides"]).ok_or(Error::DeviceConflict)?;
    if &current!=expected{return Err(Error::DeviceConflict)}
    let mirrors=profile_policy::with_mirrors(expected).ok_or(Error::DeviceConflict)?;
    let policy=&state["policy_overrides"];
    if policy["mute_ads"]!=mirrors["mute_ads"] || policy["skip_categories"]!=mirrors["skip_categories"] {
        return Err(Error::DeviceConflict);
    }
    let consent=old.tv(id).ok_or(Error::DeviceConflict)?.statistics();
    if policy["statistics"].as_str()!=Some(if consent{"1"}else{"0"}){
        return Err(Error::DeviceConflict);
    }
    Ok(())
}
// Return only the trusted canonical behavior for the requested local
// action. The caller does not submit a policy, stats, schedule or pairing.
fn custom_action_policy(old:&Registry,id:&str,revision:u64,state:&Value,action:CustomAction)->Result<Value,Error>{
    if state["id"].as_str()!=Some(id){return Err(Error::DeviceConflict)}
    if settings_revision(state)?!=revision{return Err(profile_projection::ProjectionError::Conflict.into())}
    let tv=old.tv(id).ok_or(Error::DeviceConflict)?;
    if tv.selected().is_some(){return Err(profile_registry::Error::ProfileManaged.into())}
    check_prior_policy(old,id,state)?;
    match action {
        CustomAction::Reset=>profile_policy::from_effective(&state["_settings_baseline"])
            .ok_or_else(||profile_projection::ProjectionError::InvalidState.into()),
        CustomAction::Undo=>{
            let record=&state[CUSTOM_UNDO_KEY];
            let m=record.as_object().ok_or(profile_registry::Error::Conflict)?;
            if m.len()!=3 || !["selected","previous","expected"].iter().all(|k|m.contains_key(*k))
                || !record["selected"].is_null() || &record["expected"]!=tv.custom() {
                return Err(profile_registry::Error::Conflict.into())
            }
            let previous=profile_policy::normalize(&record["previous"]).ok_or(profile_registry::Error::Conflict)?;
            let expected=profile_policy::normalize(&record["expected"]).ok_or(profile_registry::Error::Conflict)?;
            if previous!=record["previous"] || expected!=record["expected"] || previous==expected {
                return Err(profile_registry::Error::Conflict.into())
            }
            Ok(previous)
        }
    }
}
fn verify_custom_guard(old:&Registry,id:&str,state:&Value,guard:&CustomGuard)->Result<(),Error>{
    if guard.tv!=id || custom_action_policy(old,id,guard.revision,state,guard.action)?!=guard.policy {
        return Err(profile_registry::Error::Conflict.into())
    }
    Ok(())
}

#[cfg(test)]
fn stage_device(old:&Registry,next:&Registry,id:&str,revision:u64,state:&Value)->Result<Staged,Error>{
    stage_device_with_undo(old,next,id,revision,state,false)
}
fn stage_device_with_undo(old:&Registry,next:&Registry,id:&str,revision:u64,state:&Value,consume:bool)->Result<Staged,Error>{
    if state["id"].as_str()!=Some(id){return Err(Error::DeviceConflict)}
    if settings_revision(state)?!=revision{return Err(profile_projection::ProjectionError::Conflict.into())}
    check_prior_policy(old,id,state)?;
    let tv=next.tv(id).ok_or(Error::DeviceConflict)?;
    let behavior=next.effective(id).ok_or(Error::DeviceConflict)?;
    let mut projection=profile_projection::stage_projection(state,Some(Desired{
        behavior,statistics:tv.statistics(),expected_settings_revision:revision,
    }),&profile_policy::with_mirrors)?;
    // Assignment is itself a persisted binding change even when policies
    // currently match exactly. Invalidate stale per-TV settings revisions
    // and local Undo, but don't gate/mutate audio or increment segment epoch.
    let prior_tv=old.tv(id).ok_or(Error::DeviceConflict)?;
    let assigned=prior_tv.selected()!=tv.selected();
    if assigned && !projection.changed {
        let next_revision=revision.checked_add(1).ok_or(profile_projection::ProjectionError::RevisionExhausted)?;
        let m=projection.next.as_object_mut().ok_or(profile_projection::ProjectionError::InvalidState)?;
        m.insert("_settings_revision".into(),json!(next_revision));
        m.remove("_settings_undo");
        projection.changed=true;
    }
    // A Custom policy edit is the sole source of a private behavior-only
    // Undo record. Stats/schedule remain independent and are never copied.
    // Assignment clears old undo even when effective policies match;
    // named profile changes never create a per-TV Custom Undo. Explicit
    // Undo consumption removes the record in the SAME publication.
    if assigned || prior_tv.selected().is_some() || tv.selected().is_some() {
        projection.next.as_object_mut().ok_or(profile_projection::ProjectionError::InvalidState)?.remove(CUSTOM_UNDO_KEY);
    } else if prior_tv.custom()!=tv.custom() {
        let m=projection.next.as_object_mut().ok_or(profile_projection::ProjectionError::InvalidState)?;
        if consume {m.remove(CUSTOM_UNDO_KEY);}
        else {m.insert(CUSTOM_UNDO_KEY.into(),json!({
            "selected":null,"previous":prior_tv.custom(),"expected":tv.custom()
        }));}
    } else if consume {
        // A valid undo has distinct previous and expected; don't silently
        // consume its record on an impossible/no-op projection.
        return Err(profile_registry::Error::Conflict.into())
    }
    Ok(projection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::profile_registry::BALANCED_ID;
    fn id(n:usize)->String{format!("{n:032x}")}
    fn setup()->Registry{
        let templates=profile_policy::templates();
        let custom=templates.balanced.clone();
        Registry::bootstrap(templates,vec![
            LegacyTv{id:id(100),custom:custom.clone(),statistics:true,profiles:vec![]},
            LegacyTv{id:id(101),custom,statistics:false,profiles:vec![]},
        ],&profile_policy::normalize).unwrap()
    }
    fn state(registry:&Registry,id:&str)->Value{
        let mut p=profile_policy::with_mirrors(registry.effective(id).unwrap()).unwrap();
        p["statistics"]=json!(if registry.tv(id).unwrap().statistics(){"1"}else{"0"});
        p["automation_schedule"]=json!({"local":true});
        json!({"id":id,"policy_overrides":p,"connection":"connected","mute_known":true,"muted":false,
            "_settings_audio_busy":false,"_settings_revision":5,"_segment_policy_epoch":7,
            "command_pending":false,"auto_seek_pending":false,"ad_skip_pending":false,"ad_active":false,
            "_settings_undo":{"previous":"old"},"undo_segment_available":true,"_undo_segment_target":12})
    }
    fn assign(r:&Registry,id:&str)->Registry{
        r.plan(r.revision(),Operation::Assign{tv:id.into(),profile:Some(BALANCED_ID.into())},&profile_policy::normalize).unwrap().next
    }
    struct Lab(std::path::PathBuf);
    impl Lab {
        fn open()->Self{
            use std::os::unix::fs::DirBuilderExt;
            let path=std::env::temp_dir().join(format!("sbtv-runtime-shared-{}-{}",std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
            std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Lab{fn drop(&mut self){let _=std::fs::remove_dir_all(&self.0);}}
    fn legacy(n:usize,statistics:bool)->LegacyTv{
        LegacyTv{id:id(n),custom:profile_policy::templates().balanced,statistics,profiles:vec![]}
    }
    fn worker(registry:&Registry,id:&str)->(Device,std::sync::mpsc::Receiver<Value>){
        let (tx,rx)=std::sync::mpsc::sync_channel(1);
        (Device{state:std::sync::Arc::new(std::sync::Mutex::new(state(registry,id))),tx,policy:std::path::PathBuf::new()},rx)
    }
    #[test]
    fn startup_marker_blocks_missing_registry_instead_of_legacy_reseed(){
        let lab=Lab::open();
        let rt=Runtime::open_store(Store::open_test(&lab.0).unwrap(),vec![legacy(100,true)]).unwrap();
        let marker=lab.0.join("profiles-v1.seeded");
        assert_eq!(std::fs::read(&marker).unwrap().as_slice(),b"profiles-v1\n");
        drop(rt);
        std::fs::remove_file(lab.0.join("profiles-v1.json")).unwrap();
        assert!(matches!(Runtime::open_store(Store::open_test(&lab.0).unwrap(),vec![legacy(100,false)]),
            Err(Error::Storage(profile_storage::Error::MissingInitializedRegistry))));
        assert!(!lab.0.join("profiles-v1.json").exists());
        assert_eq!(std::fs::read(&marker).unwrap().as_slice(),b"profiles-v1\n");
    }
    #[test]
    fn real_local_registry_transaction_blocks_all_then_publishes_once(){
        let lab=Lab::open();
        let mut rt=Runtime::open_store(Store::open_test(&lab.0).unwrap(),vec![legacy(100,true),legacy(101,false)]).unwrap();
        let (a,rx_a)=worker(rt.registry(),&id(100));let (b,rx_b)=worker(rt.registry(),&id(101));
        // Supply reversed worker order; coordinator order derives from TV ID.
        let devices=[b,a];
        for n in [100,101]{
            assert!(matches!(rt.apply(Operation::Assign{tv:id(n),profile:Some(BALANCED_ID.into())},rt.revision(),&devices).unwrap(),Outcome::Committed{..}));
        }
        let path=lab.0.join("profiles-v1.json");
        let old_bytes=std::fs::read(&path).unwrap();
        let old_revision=rt.revision();
        devices[0].state.lock().unwrap()["_settings_audio_busy"]=json!(true);
        let before=devices.iter().map(|d|d.state.lock().unwrap().clone()).collect::<Vec<_>>();
        let mut policy=rt.registry().profile(BALANCED_ID).unwrap().policy().clone();
        policy["auto_mute_mode"]=json!("aggressive");
        policy["segment_category_modes"]=json!(super::super::segment_modes::Plan::legacy("intro").unwrap().encode());
        let op=Operation::Update{id:BALANCED_ID.into(),name:"Balanced".into(),policy};
        assert!(matches!(rt.apply(op.clone(),old_revision,&devices),Err(Error::Projection(profile_projection::ProjectionError::Busy))));
        assert_eq!(rt.revision(),old_revision);
        assert_eq!(std::fs::read(&path).unwrap(),old_bytes);
        for (d,s) in devices.iter().zip(&before){assert_eq!(*d.state.lock().unwrap(),*s);}
        devices[0].state.lock().unwrap()["_settings_audio_busy"]=json!(false);
        assert!(matches!(rt.apply(op,old_revision,&devices).unwrap(),Outcome::Committed{revision} if revision==old_revision+1));
        for d in &devices{
            let s=d.state.lock().unwrap();
            assert_eq!(s["policy_overrides"]["auto_mute_mode"],"aggressive");
            assert_eq!(s["_settings_revision"],7); // assignment + edit
            assert_eq!(s["_segment_policy_epoch"],8); // one existing hook only
            assert!(s.get("_undo_segment_target").is_none());
        }
        assert!(rx_a.try_recv().is_err()&&rx_b.try_recv().is_err());
        // Stop/start with a narrower committed TV list retains inactive
        // selected references, and startup config data cannot override Core.
        let revision=rt.revision();drop(rt);
        let rt=Runtime::open_store(Store::open_test(&lab.0).unwrap(),vec![legacy(101,true)]).unwrap();
        assert_eq!(rt.revision(),revision);
        assert_eq!(rt.inactive_ids().collect::<Vec<_>>(),vec![id(100).as_str()]);
        assert_eq!(rt.registry().attached_count(BALANCED_ID),2);
        let row=rt.public_list("epoch")["profiles"].as_array().unwrap().iter()
            .find(|p|p["id"]==BALANCED_ID).unwrap().clone();
        assert_eq!(row["active_count"],1);
        assert_eq!(row["retained_count"],1);
        assert_eq!(row["attached_count"],2);
        assert_eq!(rt.public_get("epoch",BALANCED_ID).unwrap()["profile"]["id"],BALANCED_ID);
        assert_eq!(rt.public_selection("epoch",&id(101)).unwrap()["profile_id"],BALANCED_ID);
        assert!(matches!(rt.public_selection("epoch",&id(100)),Err(Error::NotActive)));
        assert_eq!(rt.consent(&id(101)),Some(false));
        assert_eq!(rt.effective(&id(101)).unwrap()["auto_mute_mode"],"aggressive");
    }

    #[test]
    fn custom_undo_consumes_once_and_reset_preserves_current_consent_and_local_fields(){
        let lab=Lab::open();let tv=id(100);
        let mut rt=Runtime::open_store(Store::open_test(&lab.0).unwrap(),vec![legacy(100,true)]).unwrap();
        let (device,rx)=worker(rt.registry(),&tv);let devices=[device];
        let normal=rt.effective(&tv).unwrap().clone();
        let mut aggressive=normal.clone();aggressive["auto_mute_mode"]=json!("aggressive");
        {
            let mut s=devices[0].state.lock().unwrap();
            let mut baseline=profile_policy::with_mirrors(&normal).unwrap();
            baseline["statistics"]=json!("1"); // intentionally differs from later consent
            baseline["automation_schedule"]=json!({"baseline":true});
            s["_settings_baseline"]=baseline;
            s["screen_id"]=json!("fixture-pairing");
        }
        let set=|rt:&mut Runtime,p:&Value|rt.apply(Operation::SetCustom{tv:tv.clone(),policy:p.clone()},rt.revision(),&devices);
        assert!(matches!(set(&mut rt,&aggressive).unwrap(),Outcome::Committed{..}));
        {
            let s=devices[0].state.lock().unwrap();
            assert_eq!(s[CUSTOM_UNDO_KEY]["previous"],normal);
            assert_eq!(s[CUSTOM_UNDO_KEY]["expected"],aggressive);
            assert!(s[CUSTOM_UNDO_KEY]["selected"].is_null());
            assert!(rt.custom_undo_available(&tv,&s));
            assert_eq!(s["_settings_revision"],6);
        }
        devices[0].state.lock().unwrap()["_settings_audio_busy"]=json!(true);
        assert!(matches!(rt.apply(Operation::SetStatistics{tv:tv.clone(),enabled:false},rt.revision(),&devices).unwrap(),Outcome::Committed{..}));
        let old_bytes=std::fs::read(lab.0.join("profiles-v1.json")).unwrap();
        let before=devices[0].state.lock().unwrap().clone();
        assert!(rt.custom_undo_available(&tv,&before));
        assert!(matches!(rt.undo_custom(&tv,rt.revision(),6,&devices),Err(Error::Projection(profile_projection::ProjectionError::Conflict))));
        assert!(matches!(rt.undo_custom(&tv,rt.revision(),7,&devices),Err(Error::Projection(profile_projection::ProjectionError::Busy))));
        assert_eq!(*devices[0].state.lock().unwrap(),before);
        assert_eq!(std::fs::read(lab.0.join("profiles-v1.json")).unwrap(),old_bytes);
        devices[0].state.lock().unwrap()["_settings_audio_busy"]=json!(false);
        assert!(matches!(rt.undo_custom(&tv,rt.revision(),7,&devices).unwrap(),Outcome::Committed{..}));
        {
            let s=devices[0].state.lock().unwrap();
            assert_eq!(rt.effective(&tv),Some(&normal));
            assert_eq!(s["policy_overrides"]["statistics"],"0");
            assert_eq!(s["policy_overrides"]["automation_schedule"],json!({"local":true}));
            assert_eq!(s["screen_id"],"fixture-pairing");
            assert_eq!(s["_settings_revision"],8);
            assert!(s.get(CUSTOM_UNDO_KEY).is_none());
            assert!(!rt.custom_undo_available(&tv,&s));
        }
        assert!(matches!(rt.undo_custom(&tv,rt.revision(),8,&devices),Err(Error::Registry(profile_registry::Error::Conflict))));
        set(&mut rt,&aggressive).unwrap();
        // Reset can itself be undone, but only behavior (no old consent).
        assert!(matches!(rt.reset_custom(&tv,rt.revision(),9,&devices).unwrap(),Outcome::Committed{..}));
        {
            let s=devices[0].state.lock().unwrap();
            assert_eq!(s[CUSTOM_UNDO_KEY]["previous"],aggressive);
            assert_eq!(s[CUSTOM_UNDO_KEY]["expected"],normal);
            assert_eq!(s["policy_overrides"]["statistics"],"0");
            assert_eq!(s["policy_overrides"]["automation_schedule"],json!({"local":true}));
            assert_eq!(s["_settings_revision"],10);
        }
        assert!(matches!(rt.reset_custom(&tv,rt.revision(),10,&devices).unwrap(),Outcome::Unchanged{..}));
        assert!(rt.custom_undo_available(&tv,&devices[0].state.lock().unwrap()));
        assert!(matches!(rt.undo_custom(&tv,rt.revision(),10,&devices).unwrap(),Outcome::Committed{..}));
        assert_eq!(rt.effective(&tv),Some(&aggressive));
        assert_eq!(rt.consent(&tv),Some(false));
        assert!(devices[0].state.lock().unwrap().get(CUSTOM_UNDO_KEY).is_none());
        set(&mut rt,&normal).unwrap(); // local revision 12, new undo record
        devices[0].state.lock().unwrap()["_settings_audio_busy"]=json!(true);
        // Equal behavior assignment changes reference only, clears old undo.
        assert!(matches!(rt.apply(Operation::Assign{tv:tv.clone(),profile:Some(BALANCED_ID.into())},rt.revision(),&devices).unwrap(),Outcome::Committed{..}));
        assert!(devices[0].state.lock().unwrap().get(CUSTOM_UNDO_KEY).is_none());
        assert!(matches!(rt.reset_custom(&tv,rt.revision(),13,&devices),Err(Error::Registry(profile_registry::Error::ProfileManaged))));
        assert!(matches!(rt.undo_custom(&tv,rt.revision(),13,&devices),Err(Error::Registry(profile_registry::Error::ProfileManaged))));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn equal_assignment_stales_revision_without_audio_or_segment_mutation(){
        let old=setup();let tv=id(100);let next=assign(&old,&tv);
        let mut state=state(&old,&tv);state["_settings_audio_busy"]=json!(true);
        let p=stage_device(&old,&next,&tv,5,&state).unwrap();
        assert!(p.changed&&!p.segment_changed);
        assert_eq!(p.next["_settings_revision"],6);
        assert!(p.next.get("_settings_undo").is_none());
        for key in ["_settings_audio_busy","_segment_policy_epoch","_undo_segment_target","policy_overrides"]{
            assert_eq!(p.next[key],state[key]);
        }
        assert_eq!(state["_settings_revision"],5);
    }
    #[test]
    fn linked_edit_preflight_rejects_owner_and_out_of_band_changes(){
        let old=assign(&setup(),&id(100));
        let old=assign(&old,&id(101));
        let mut policy=old.profile(BALANCED_ID).unwrap().policy().clone();
        policy["auto_mute_mode"]=json!("aggressive");
        let next=old.plan(old.revision(),Operation::Update{id:BALANCED_ID.into(),name:"Balanced".into(),policy},&profile_policy::normalize).unwrap().next;
        let a=state(&old,&id(100));let mut b=state(&old,&id(101));
        b["_settings_audio_busy"]=json!(true);
        assert!(stage_device(&old,&next,&id(100),5,&a).is_ok());
        assert!(matches!(stage_device(&old,&next,&id(101),5,&b),Err(Error::Projection(profile_projection::ProjectionError::Busy))));
        assert_eq!(a["_settings_revision"],5);assert_eq!(b["_settings_revision"],5);
        b["_settings_audio_busy"]=json!(false);
        b["policy_overrides"]["statistics"]=json!("1");
        assert!(matches!(stage_device(&old,&next,&id(101),5,&b),Err(Error::DeviceConflict)));
        assert!(matches!(stage_device(&old,&next,&id(100),4,&a),Err(Error::Projection(profile_projection::ProjectionError::Conflict))));
    }
}
