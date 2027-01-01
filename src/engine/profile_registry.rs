// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure Core model for reusable automation profiles. No disk, IPC, clocks,
//! worker locks, randomness or commands. Integrator owns all transactions.
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_TVS: usize = 64;
pub const MAX_LEGACY_PROFILES_PER_TV: usize = 8;
// All formerly valid per-TV snapshots plus the three built-ins can migrate.
pub const MAX_PROFILES: usize = MAX_TVS * MAX_LEGACY_PROFILES_PER_TV + 3;
pub const MAX_POLICY_BYTES: usize = 4095;
pub const MAX_REGISTRY_BYTES: usize = 1024 * 1024;
pub const MAX_NAME_BYTES: usize = 64;
pub const BALANCED_ID: &str = "00000000000000000000000000000001";
pub const AGGRESSIVE_ID: &str = "00000000000000000000000000000002";
pub const MONITOR_ID: &str = "00000000000000000000000000000003";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Conflict,
    InvalidId,
    InvalidName,
    InvalidPolicy,
    InvalidData,
    DuplicateId,
    DuplicateName,
    NotFound,
    ProfileInUse,
    ProfileManaged,
    ProfileLimit,
    TvLimit,
    PolicySizeLimit,
    RegistrySizeLimit,
    RevisionExhausted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    id: String,
    name: String,
    policy: Value,
}
impl Profile {
    pub fn id(&self) -> &str { &self.id }
    pub fn name(&self) -> &str { &self.name }
    pub fn policy(&self) -> &Value { &self.policy }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tv {
    selected: Option<String>,
    custom: Value,
    statistics: bool,
}
impl Tv {
    pub fn selected(&self) -> Option<&str> { self.selected.as_deref() }
    pub fn custom(&self) -> &Value { &self.custom }
    pub fn statistics(&self) -> bool { self.statistics }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Registry {
    revision: u64,
    profiles: BTreeMap<String, Profile>,
    tvs: BTreeMap<String, Tv>,
}

// External adapter validates the EXACT behavior-only keys/types, the complete
// canonical plan, and excludes device identity, statistics, credentials, etc.
// Returns a normalized object or None; registry does not interpret semantics.
// Adapter must supply complete policies for legacy records and templates.
#[cfg(test)]
pub struct Templates {
    pub balanced: Value,
    pub aggressive: Value,
    pub monitor_only: Value,
}
#[cfg(test)]
pub struct LegacyProfile {
    // Adapter supplies fresh, opaque IDs; never expose old TV IDs as profile IDs.
    pub id: String,
    pub name: String,
    pub policy: Value,
}
#[cfg(test)]
pub struct LegacyTv {
    pub id: String,
    pub custom: Value,
    pub statistics: bool,
    pub profiles: Vec<LegacyProfile>,
}

// All operations require registry-wide CAS. Adapter adds process epoch to the
// token, creates IDs internally (not client-controlled), and manages replay.
#[derive(Clone, Debug)]
#[cfg(test)]
pub enum Operation {
    Create { id: String, name: String, policy: Value },
    Update { id: String, name: String, policy: Value },
    Rename { id: String, name: String },
    Delete { id: String },
    Assign { tv: String, profile: Option<String> },
    SetCustom { tv: String, policy: Value },
    SetStatistics { tv: String, enabled: bool },
    RegisterTv { id: String, custom: Value, statistics: bool },
    RemoveTv { id: String },
}
#[derive(Clone, Debug, PartialEq)]
#[cfg(test)]
pub struct Change {
    // Caller must persist next atomically and then publish under worker locks.
    pub next: Registry,
    pub changed: bool,
    // All TV states whose assignment, custom snapshot, effective policy, or
    // statistics consent changed. Created/removed TVs are also included.
    pub changed_tvs: BTreeSet<String>,
    // Existing TVs whose effective behavior changes; must pass audio+busy
    // checks atomically. New/removing TV lifecycle requires its own gate.
    pub behavior_changed: BTreeSet<String>,
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn check_id(id: &str) -> Result<(), Error> {
    if valid_id(id) { Ok(()) } else { Err(Error::InvalidId) }
}
fn check_name_shape(name: &str) -> Result<(), Error> {
    // Match old shape semantics, including UTF-8 byte bound.
    if !name.is_empty() && name.len() <= MAX_NAME_BYTES &&
        name.trim_matches(|c: char| c.is_ascii_whitespace()) == name &&
        !name.chars().any(char::is_control) {
        Ok(())
    } else { Err(Error::InvalidName) }
}
// Unicode lowercase is deterministic and locale-independent. Do not
// persist translated UI labels or use platform collation to identify names.
fn name_key(name: &str) -> String { name.to_lowercase() }
fn reserved_name(name: &str) -> bool { name_key(name) == "custom" }
fn check_name(name: &str) -> Result<(), Error> {
    check_name_shape(name)?;
    if reserved_name(name) { Err(Error::InvalidName) } else { Ok(()) }
}
fn normalize(policy: &Value, validate: &impl Fn(&Value) -> Option<Value>) -> Result<Value, Error> {
    // Check both input and canonical output, so a validator cannot admit a
    // huge input, or expand it beyond the bounded original policy size.
    if !policy.is_object() { return Err(Error::InvalidPolicy); }
    if serde_json::to_vec(policy).map_err(|_| Error::InvalidPolicy)?.len() > MAX_POLICY_BYTES {
        return Err(Error::PolicySizeLimit);
    }
    let normalized=validate(policy).filter(Value::is_object).ok_or(Error::InvalidPolicy)?;
    if serde_json::to_vec(&normalized).map_err(|_| Error::InvalidPolicy)?.len() > MAX_POLICY_BYTES {
        return Err(Error::PolicySizeLimit);
    }
    Ok(normalized)
}
fn exact_keys(v: &Value, keys: &[&str]) -> bool {
    v.as_object().is_some_and(|m| m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)))
}
fn str_field<'a>(v: &'a Value, key: &str) -> Result<&'a str, Error> {
    v[key].as_str().ok_or(Error::InvalidData)
}
#[cfg(test)]
fn check_size(registry: &Registry) -> Result<(), Error> {
    if serde_json::to_vec(&registry.to_value()).map_err(|_| Error::InvalidData)?.len() > MAX_REGISTRY_BYTES {
        Err(Error::RegistrySizeLimit)
    } else { Ok(()) }
}

impl Registry {
    pub fn revision(&self) -> u64 { self.revision }
    pub fn profiles(&self) -> impl Iterator<Item=&Profile> { self.profiles.values() }
    pub fn profile(&self, id: &str) -> Option<&Profile> { self.profiles.get(id) }
    pub fn tv(&self, id: &str) -> Option<&Tv> { self.tvs.get(id) }
    pub fn tv_ids(&self) -> impl Iterator<Item=&str> { self.tvs.keys().map(String::as_str) }
    pub fn attached_count(&self, profile: &str) -> usize {
        self.tvs.values().filter(|t| t.selected.as_deref() == Some(profile)).count()
    }
    pub fn effective(&self, id: &str) -> Option<&Value> {
        let tv = self.tvs.get(id)?;
        match &tv.selected {
            Some(id) => self.profiles.get(id).map(Profile::policy),
            None => Some(&tv.custom),
        }
    }
    fn name_used(&self, name: &str, except: Option<&str>) -> bool {
        let key=name_key(name);
        self.profiles.values().any(|p| except != Some(p.id.as_str()) && name_key(&p.name)==key)
    }
    fn insert_profile(&mut self, id: String, name: String, policy: Value) -> Result<(), Error> {
        check_id(&id)?;
        check_name(&name)?;
        if self.profiles.contains_key(&id) { return Err(Error::DuplicateId); }
        if self.name_used(&name,None) { return Err(Error::DuplicateName); }
        if self.profiles.len() >= MAX_PROFILES { return Err(Error::ProfileLimit); }
        self.profiles.insert(id.clone(), Profile{id,name,policy});
        Ok(())
    }

    // Called only when the canonical registry does not exist, never on normal
    // startup. Seed 3 ordinary deletable/renamable templates; do not re-seed
    // after deletion. Old "profile.apply" copied values and did not bind TVs.
    // Migration is all-or-error: no truncation, skipping invalid records,
    // silent reassignment, or partial result. Adapter sorts/loads sidecars from
    // registered TVs only, normalizing missing legacy fields before this call.
    #[cfg(test)]
    pub fn bootstrap(
        templates: Templates,
        mut legacy: Vec<LegacyTv>,
        validate: &impl Fn(&Value) -> Option<Value>,
    ) -> Result<Self, Error> {
        if legacy.len() > MAX_TVS { return Err(Error::TvLimit); }
        let mut r = Self{revision:0,profiles:BTreeMap::new(),tvs:BTreeMap::new()};
        // Track supplied IDs even when exact duplicate profiles are merged.
        let mut ids = BTreeSet::new();
        // Track original names separately from generated suffixes, so a
        // genuine legacy name "Evening (2)" is never merged merely because
        // another profile named "Evening" was renamed to that candidate.
        let mut originals: BTreeMap<String,Vec<Value>> = BTreeMap::new();
        for (id,name,policy) in [
            (BALANCED_ID,"Balanced",templates.balanced),
            (AGGRESSIVE_ID,"Aggressive",templates.aggressive),
            (MONITOR_ID,"Monitor only",templates.monitor_only),
        ] {
            let policy=normalize(&policy,validate)?;
            originals.entry(name.into()).or_default().push(policy.clone());
            r.insert_profile(id.into(),name.into(),policy)?;
            ids.insert(id.to_owned());
        }
        legacy.sort_by(|a,b| a.id.cmp(&b.id));
        for old in legacy {
            check_id(&old.id)?;
            if r.tvs.contains_key(&old.id) { return Err(Error::DuplicateId); }
            if old.profiles.len() > MAX_LEGACY_PROFILES_PER_TV { return Err(Error::ProfileLimit); }
            let custom=normalize(&old.custom,validate)?;
            r.tvs.insert(old.id, Tv{selected:None,custom,statistics:old.statistics});
            for p in old.profiles {
                check_id(&p.id)?;
                // A previously valid legacy "Custom" profile is retained
                // under a suffixed name; this name is now reserved by UI.
                check_name_shape(&p.name)?;
                if !ids.insert(p.id.clone()) { return Err(Error::DuplicateId); }
                let policy=normalize(&p.policy,validate)?;
                // Identical name AND behavior can share one record. Same-name
                // distinct policy is retained with a deterministic suffix.
                let seen=originals.entry(p.name.clone()).or_default();
                if seen.contains(&policy) { continue; }
                seen.push(policy.clone());
                let name=r.migration_name(&p.name)?;
                r.insert_profile(p.id,name,policy)?;
            }
        }
        check_size(&r)?;
        Ok(r)
    }

    #[cfg(test)]
    fn migration_name(&self, original: &str) -> Result<String, Error> {
        // Exact original-name duplicates were considered by bootstrap;
        // choose a distinct display name for every remaining profile.
        for i in 1..=MAX_PROFILES+1 {
            let name = if i == 1 { original.to_owned() } else {
                let suffix = format!(" ({i})");
                let mut n=(MAX_NAME_BYTES-suffix.len()).min(original.len());
                while !original.is_char_boundary(n) { n-=1; }
                format!("{}{}",original[..n].trim_end_matches(|c:char|c.is_ascii_whitespace()),suffix)
            };
            if !reserved_name(&name) && !self.name_used(&name,None) { return Ok(name); }
        }
        Err(Error::ProfileLimit)
    }

    /// Reconcile the committed configured TV set on startup. Existing
    /// records are canonical; never reload their stale legacy sidecars.
    /// Retain absent records (inactive) until an explicit confirmed removal.
    /// All genuinely new TVs and their unmigrated legacy profiles are
    /// added together with a single revision, or nothing is returned.
    #[cfg(test)]
    pub fn reconcile_configured(
        &self,
        configured: &[LegacyTv],
        validate: &impl Fn(&Value)->Option<Value>,
    ) -> Result<Change,Error> {
        if configured.len()>MAX_TVS {return Err(Error::TvLimit);}
        let mut rows=configured.iter().collect::<Vec<_>>();
        rows.sort_by(|a,b|a.id.cmp(&b.id));
        let mut active=BTreeSet::new();
        let mut next=self.clone();
        let mut added=BTreeSet::new();
        let mut ids=self.profiles.keys().cloned().collect::<BTreeSet<_>>();
        ids.extend([BALANCED_ID.to_owned(),AGGRESSIVE_ID.to_owned(),MONITOR_ID.to_owned()]);
        let mut originals:BTreeMap<String,Vec<Value>>=BTreeMap::new();
        for p in self.profiles.values() {
            originals.entry(p.name.clone()).or_default().push(p.policy.clone());
        }
        for old in rows {
            check_id(&old.id)?;
            if !active.insert(old.id.clone()) {return Err(Error::DuplicateId);}
            if next.tvs.contains_key(&old.id) {continue;}
            if next.tvs.len()>=MAX_TVS {return Err(Error::TvLimit);}
            if old.profiles.len()>MAX_LEGACY_PROFILES_PER_TV {return Err(Error::ProfileLimit);}
            let custom=normalize(&old.custom,validate)?;
            next.tvs.insert(old.id.clone(),Tv{selected:None,custom,statistics:old.statistics});
            added.insert(old.id.clone());
            for p in &old.profiles {
                check_id(&p.id)?;
                check_name_shape(&p.name)?;
                if !ids.insert(p.id.clone()) {return Err(Error::DuplicateId);}
                let policy=normalize(&p.policy,validate)?;
                let seen=originals.entry(p.name.clone()).or_default();
                if seen.contains(&policy) {continue;}
                seen.push(policy.clone());
                let name=next.migration_name(&p.name)?;
                next.insert_profile(p.id.clone(),name,policy)?;
            }
        }
        if added.is_empty() {
            return Ok(Change{next,changed:false,changed_tvs:added,behavior_changed:BTreeSet::new()});
        }
        next.revision=self.revision.checked_add(1).ok_or(Error::RevisionExhausted)?;
        check_size(&next)?;
        Ok(Change{next,changed:true,changed_tvs:added,behavior_changed:BTreeSet::new()})
    }

    pub fn to_value(&self) -> Value {
        let profiles: Vec<Value> = self.profiles.values().map(|p|
            json!({"id":p.id,"name":p.name,"policy":p.policy})).collect();
        let tvs: Vec<Value> = self.tvs.iter().map(|(id,t)|
            json!({"id":id,"selected":t.selected,"custom":t.custom,"statistics":t.statistics})).collect();
        json!({"schema":1,"templates_seeded":true,"revision":self.revision,"profiles":profiles,"tvs":tvs})
    }

    // Parse an already duplicate-key-checked JSON value. Adapter must bound
    // raw bytes before parsing, use its strict duplicate-key parser, and
    // never turn corrupt canonical data into a fresh empty registry.
    pub fn from_value(value: &Value, validate: &impl Fn(&Value)->Option<Value>) -> Result<Self,Error> {
        if !exact_keys(value,&["schema","templates_seeded","revision","profiles","tvs"]) ||
            value["schema"] != 1 || value["templates_seeded"] != true {
            return Err(Error::InvalidData);
        }
        let revision=value["revision"].as_u64().ok_or(Error::InvalidData)?;
        let profiles=value["profiles"].as_array().ok_or(Error::InvalidData)?;
        let tvs=value["tvs"].as_array().ok_or(Error::InvalidData)?;
        if profiles.len()>MAX_PROFILES { return Err(Error::ProfileLimit); }
        if tvs.len()>MAX_TVS { return Err(Error::TvLimit); }
        // Reject oversized parsed values; never truncate.
        if serde_json::to_vec(value).map_err(|_|Error::InvalidData)?.len()>MAX_REGISTRY_BYTES {
            return Err(Error::RegistrySizeLimit);
        }
        let mut r=Self{revision,profiles:BTreeMap::new(),tvs:BTreeMap::new()};
        for p in profiles {
            if !exact_keys(p,&["id","name","policy"]) { return Err(Error::InvalidData); }
            let policy=normalize(&p["policy"],validate)?;
            if p["policy"]!=policy { return Err(Error::InvalidData); }
            r.insert_profile(str_field(p,"id")?.into(),str_field(p,"name")?.into(),policy)?;
        }
        for t in tvs {
            if !exact_keys(t,&["id","selected","custom","statistics"]) { return Err(Error::InvalidData); }
            let id=str_field(t,"id")?;
            check_id(id)?;
            if r.tvs.contains_key(id) { return Err(Error::DuplicateId); }
            let selected=if t["selected"].is_null() { None } else {
                let id=str_field(t,"selected")?;
                check_id(id)?;
                if !r.profiles.contains_key(id) { return Err(Error::InvalidData); }
                Some(id.to_owned())
            };
            let custom=normalize(&t["custom"],validate)?;
            if t["custom"]!=custom { return Err(Error::InvalidData); }
            let statistics=t["statistics"].as_bool().ok_or(Error::InvalidData)?;
            r.tvs.insert(id.into(),Tv{selected,custom,statistics});
        }
        Ok(r)
    }

    // Pure plan for a private stopped-service restore. The transaction
    // adapter must first verify exact paired-TV identity for matched IDs and
    // hold its lifecycle/config writer guard. No files or workers are touched.
    #[cfg(test)]
    pub fn plan_restore(
        &self, expected_revision:u64, saved:&Registry, matched:&BTreeSet<String>,
        include_unassigned_profiles:bool, validate:&impl Fn(&Value)->Option<Value>,
    )->Result<Change,Error>{
        if expected_revision!=self.revision{return Err(Error::Conflict);}
        let mut next=self.clone();
        let mut incoming=BTreeSet::new();
        for id in matched{
            check_id(id)?;
            if !self.tvs.contains_key(id){return Err(Error::NotFound);}
            let row=saved.tvs.get(id).ok_or(Error::NotFound)?;
            if let Some(profile)=&row.selected{incoming.insert(profile.clone());}
        }
        if include_unassigned_profiles{incoming.extend(saved.profiles.keys().cloned());}
        for id in incoming{
            let profile=saved.profiles.get(&id).ok_or(Error::InvalidData)?;
            if self.profiles.get(&id).is_some_and(|old|old!=profile) &&
                self.tvs.iter().any(|(tv,row)|row.selected.as_deref()==Some(id.as_str())&&!matched.contains(tv)){
                return Err(Error::ProfileInUse);
            }
            next.profiles.insert(id,profile.clone());
        }
        for id in matched{next.tvs.insert(id.clone(),saved.tvs.get(id).ok_or(Error::NotFound)?.clone());}
        self.finish_offline(next,validate)
    }

    // Pure Re-pair plan. The trusted adapter must validate the fresh explicit
    // target identity, absence of policy/statistics/local-history sidecars,
    // and derive the genesis Custom default from trusted config, not input.
    // Source registry row is retained; counters are a separate transaction.
    #[cfg(test)]
    pub fn plan_repair_copy(
        &self, expected_revision:u64, source:&str,target:&str,
        genesis_custom:&Value,genesis_statistics:bool,
        validate:&impl Fn(&Value)->Option<Value>,
    )->Result<Change,Error>{
        if expected_revision!=self.revision{return Err(Error::Conflict);}
        check_id(source)?;check_id(target)?;
        if source==target{return Err(Error::Conflict);}
        let old=self.tvs.get(source).ok_or(Error::NotFound)?;
        let genesis=normalize(genesis_custom,validate)?;
        if let Some(dest)=self.tvs.get(target){
            if dest.selected.is_some()||dest.custom!=genesis||dest.statistics!=genesis_statistics{
                return Err(Error::Conflict);
            }
        }else if self.tvs.len()>=MAX_TVS{return Err(Error::TvLimit)}
        // A newly paired target may not have started Core yet. The trusted
        // stopped adapter must still prove its exact committed UCI identity
        // and absence of all target sidecars before this pure plan is used.
        let mut next=self.clone();
        next.tvs.insert(target.into(),old.clone());
        self.finish_offline(next,validate)
    }

    #[cfg(test)]
    fn finish_offline(&self,mut next:Registry,validate:&impl Fn(&Value)->Option<Value>)->Result<Change,Error>{
        if next==*self{return Ok(Change{next,changed:false,changed_tvs:BTreeSet::new(),behavior_changed:BTreeSet::new()});}
        next.revision=self.revision.checked_add(1).ok_or(Error::RevisionExhausted)?;
        // Re-run canonical Rust validation, including exact Unicode name
        // collision rules, u64 revision, dangling refs and size bounds.
        let next=Registry::from_value(&next.to_value(),validate)?;
        let mut changed_tvs=BTreeSet::new();let mut behavior_changed=BTreeSet::new();
        for id in self.tvs.keys().chain(next.tvs.keys()){
            let old=self.effective(id);let new=next.effective(id);
            if self.tvs.get(id)!=next.tvs.get(id)||old!=new{changed_tvs.insert(id.clone());}
            if old.is_some()&&new.is_some()&&old!=new{behavior_changed.insert(id.clone());}
        }
        Ok(Change{next,changed:true,changed_tvs,behavior_changed})
    }

    #[cfg(test)]
    pub fn plan(
        &self,
        expected_revision: u64,
        op: Operation,
        validate: &impl Fn(&Value)->Option<Value>,
    ) -> Result<Change,Error> {
        if expected_revision != self.revision { return Err(Error::Conflict); }
        let mut next=self.clone();
        match op {
            Operation::Create{id,name,policy} => {
                // Reserve the seed IDs globally (even after a user deletes a
                // template) so no ordinary creation revives that identity.
                if [BALANCED_ID,AGGRESSIVE_ID,MONITOR_ID].contains(&id.as_str()) {
                    return Err(Error::DuplicateId);
                }
                next.insert_profile(id,name,normalize(&policy,validate)?)?;
            }
            Operation::Update{id,name,policy} => {
                check_id(&id)?;
                check_name(&name)?;
                if !next.profiles.contains_key(&id) { return Err(Error::NotFound); }
                if next.name_used(&name,Some(&id)) { return Err(Error::DuplicateName); }
                let policy=normalize(&policy,validate)?;
                let p=next.profiles.get_mut(&id).unwrap();
                // A form save changing name and behavior is a single CAS
                // and registry commit. No intermediate renamed old policy.
                p.name=name;
                p.policy=policy;
            }
            Operation::Rename{id,name} => {
                check_id(&id)?;
                check_name(&name)?;
                if !next.profiles.contains_key(&id) { return Err(Error::NotFound); }
                if next.name_used(&name,Some(&id)) { return Err(Error::DuplicateName); }
                next.profiles.get_mut(&id).unwrap().name=name;
            }
            Operation::Delete{id} => {
                check_id(&id)?;
                if !next.profiles.contains_key(&id) { return Err(Error::NotFound); }
                if next.attached_count(&id)>0 { return Err(Error::ProfileInUse); }
                next.profiles.remove(&id);
            }
            Operation::Assign{tv,profile} => {
                check_id(&tv)?;
                if let Some(id)=&profile {
                    check_id(id)?;
                    if !next.profiles.contains_key(id) { return Err(Error::NotFound); }
                }
                next.tvs.get_mut(&tv).ok_or(Error::NotFound)?.selected=profile;
                // Always keep custom independently. Switching back to Custom
                // restores the former custom snapshot, not the named policy.
            }
            Operation::SetCustom{tv,policy} => {
                check_id(&tv)?;
                let t=next.tvs.get_mut(&tv).ok_or(Error::NotFound)?;
                if t.selected.is_some() { return Err(Error::ProfileManaged); }
                t.custom=normalize(&policy,validate)?;
            }
            Operation::SetStatistics{tv,enabled} => {
                check_id(&tv)?;
                next.tvs.get_mut(&tv).ok_or(Error::NotFound)?.statistics=enabled;
            }
            Operation::RegisterTv{id,custom,statistics} => {
                check_id(&id)?;
                if next.tvs.contains_key(&id) { return Err(Error::DuplicateId); }
                if next.tvs.len()>=MAX_TVS { return Err(Error::TvLimit); }
                next.tvs.insert(id,Tv{selected:None,custom:normalize(&custom,validate)?,statistics});
            }
            Operation::RemoveTv{id} => {
                check_id(&id)?;
                next.tvs.remove(&id).ok_or(Error::NotFound)?;
            }
        }
        if next == *self {
            return Ok(Change{next,changed:false,changed_tvs:BTreeSet::new(),behavior_changed:BTreeSet::new()});
        }
        next.revision=self.revision.checked_add(1).ok_or(Error::RevisionExhausted)?;
        check_size(&next)?;
        let mut changed_tvs=BTreeSet::new();
        let mut behavior_changed=BTreeSet::new();
        for id in self.tvs.keys().chain(next.tvs.keys()) {
            let old=self.effective(id);
            let new=next.effective(id);
            if self.tvs.get(id)!=next.tvs.get(id) || old!=new {
                changed_tvs.insert(id.clone());
            }
            if old.is_some() && new.is_some() && old!=new {
                behavior_changed.insert(id.clone());
            }
        }
        Ok(Change{next,changed:true,changed_tvs,behavior_changed})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Tiny injected stand-in for production complete behavior schema. The
    // real validator is separate and must reject all non-behavior keys.
    fn validator(v: &Value) -> Option<Value> {
        if !exact_keys(v,&["mode"]) { return None; }
        let mode=v["mode"].as_str()?;
        ["normal","aggressive","monitor","custom"].contains(&mode).then(||json!({"mode":mode}))
    }
    fn policy(mode:&str)->Value {json!({"mode":mode})}
    fn templates()->Templates {Templates{balanced:policy("normal"),aggressive:policy("aggressive"),monitor_only:policy("monitor")}}
    fn id(n:usize)->String {format!("{n:032x}")}
    fn legacy(n:usize,statistics:bool,profiles:Vec<LegacyProfile>)->LegacyTv{
        LegacyTv{id:id(n),custom:policy("custom"),statistics,profiles}
    }
    fn change(r:&Registry,op:Operation)->Change {r.plan(r.revision(),op,&validator).unwrap()}
    #[test]
    fn offline_restore_keeps_unmatched_and_one_revision(){
        let mut r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![]),legacy(101,false,vec![]),legacy(102,true,vec![])],&validator).unwrap();
        for n in [100,101]{r=change(&r,Operation::Assign{tv:id(n),profile:Some(BALANCED_ID.into())}).next;}
        let saved=change(&r,Operation::Update{id:BALANCED_ID.into(),name:"Evening".into(),policy:policy("aggressive")}).next;
        let first=BTreeSet::from([id(100)]);
        assert_eq!(r.plan_restore(r.revision(),&saved,&first,true,&validator),Err(Error::ProfileInUse));
        let both=BTreeSet::from([id(100),id(101)]);
        assert_eq!(r.plan_restore(r.revision()+1,&saved,&both,true,&validator),Err(Error::Conflict));
        let c=r.plan_restore(r.revision(),&saved,&both,true,&validator).unwrap();
        assert_eq!(c.next.revision(),r.revision()+1);
        assert_eq!(c.behavior_changed,both);
        assert_eq!(c.next.tv(&id(102)),r.tv(&id(102)));
        assert_eq!(c.next.effective(&id(100)),Some(&policy("aggressive")));
        assert_eq!(r.effective(&id(100)),Some(&policy("normal")));
        assert!(!c.next.plan_restore(c.next.revision(),&saved,&both,true,&validator).unwrap().changed);
    }
    #[test]
    fn offline_repair_accepts_genesis_but_never_occupied_target(){
        let mut r=Registry::bootstrap(templates(),vec![legacy(100,false,vec![]),legacy(101,true,vec![])],&validator).unwrap();
        r=change(&r,Operation::Assign{tv:id(100),profile:Some(AGGRESSIVE_ID.into())}).next;
        let c=r.plan_repair_copy(r.revision(),&id(100),&id(101),&policy("custom"),true,&validator).unwrap();
        assert_eq!(c.next.revision(),r.revision()+1);
        assert_eq!(c.next.tv(&id(100)),r.tv(&id(100)));
        assert_eq!(c.next.tv(&id(101)),r.tv(&id(100)));
        assert_eq!(c.changed_tvs,BTreeSet::from([id(101)]));
        assert_eq!(c.next.plan_repair_copy(c.next.revision(),&id(100),&id(101),&policy("custom"),true,&validator),Err(Error::Conflict));
        let fresh=r.plan_repair_copy(r.revision(),&id(100),&id(102),&policy("custom"),true,&validator).unwrap();
        assert_eq!(fresh.next.tv(&id(102)),r.tv(&id(100)));
        assert_eq!(fresh.next.revision(),r.revision()+1);
    }
    #[test]
    fn offline_restore_uses_full_u64_and_canonical_name_validation(){
        let r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![])],&validator).unwrap();
        let saved=change(&r,Operation::Create{id:id(201),name:"ä".into(),policy:policy("normal")}).next;
        let current=change(&r,Operation::Create{id:id(202),name:"Ä".into(),policy:policy("normal")}).next;
        let matched=BTreeSet::from([id(100)]);
        assert_eq!(current.plan_restore(current.revision(),&saved,&matched,true,&validator),Err(Error::DuplicateName));
        let mut max=r.to_value();max["revision"]=json!(u64::MAX);
        let max=Registry::from_value(&max,&validator).unwrap();
        assert_eq!(max.plan_restore(u64::MAX,&saved,&matched,true,&validator),Err(Error::RevisionExhausted));
    }
    #[test]
    fn bootstrap_custom_seed_once_and_safe_reload() {
        let mut r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![]),legacy(101,false,vec![])],&validator).unwrap();
        assert_eq!(r.profiles().count(),3);
        assert_eq!(r.profile(BALANCED_ID).unwrap().name(),"Balanced");
        assert_eq!(r.profile(AGGRESSIVE_ID).unwrap().name(),"Aggressive");
        assert_eq!(r.profile(MONITOR_ID).unwrap().name(),"Monitor only");
        for n in [100,101] {
            assert_eq!(r.tv(&id(n)).unwrap().selected(),None);
            assert_eq!(r.effective(&id(n)),Some(&policy("custom")));
        }
        assert!(r.tv(&id(100)).unwrap().statistics());
        assert!(!r.tv(&id(101)).unwrap().statistics());
        r=change(&r,Operation::Delete{id:MONITOR_ID.into()}).next;
        assert_eq!(Registry::from_value(&r.to_value(),&validator).unwrap(),r);
        assert!(r.profile(MONITOR_ID).is_none());
        assert_eq!(r.plan(r.revision(),Operation::Create{id:MONITOR_ID.into(),name:"Other".into(),policy:policy("normal")},&validator),Err(Error::DuplicateId));
    }
    #[test]
    fn shared_edit_affects_only_attached_tvs_and_custom_independence() {
        let mut r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![]),legacy(101,false,vec![]),legacy(102,true,vec![])],&validator).unwrap();
        for n in [100,101] {
            let c=change(&r,Operation::Assign{tv:id(n),profile:Some(BALANCED_ID.into())});
            assert_eq!(c.behavior_changed,BTreeSet::from([id(n)]));
            assert_eq!(c.changed_tvs,BTreeSet::from([id(n)]));
            r=c.next;
        }
        let old=r.clone();
        let c=change(&r,Operation::Update{id:BALANCED_ID.into(),name:"Balanced".into(),policy:policy("aggressive")});
        assert_eq!(c.changed_tvs,BTreeSet::from([id(100),id(101)]));
        assert_eq!(c.behavior_changed,c.changed_tvs);
        assert_eq!(old.effective(&id(100)),Some(&policy("normal")));
        r=c.next;
        assert_eq!(r.effective(&id(100)),Some(&policy("aggressive")));
        assert_eq!(r.effective(&id(101)),Some(&policy("aggressive")));
        assert_eq!(r.effective(&id(102)),Some(&policy("custom")));
        assert!(r.tv(&id(100)).unwrap().statistics());
        assert!(!r.tv(&id(101)).unwrap().statistics());
        assert_eq!(r.plan(r.revision(),Operation::SetCustom{tv:id(100),policy:policy("normal")},&validator),Err(Error::ProfileManaged));
        let c=change(&r,Operation::Rename{id:BALANCED_ID.into(),name:"Evening".into()});
        assert!(c.changed_tvs.is_empty()&&c.behavior_changed.is_empty());
        r=c.next;
        assert_eq!(r.tv(&id(100)).unwrap().selected(),Some(BALANCED_ID));
        assert_eq!(r.profile(BALANCED_ID).unwrap().name(),"Evening");
        assert_eq!(r.plan(r.revision(),Operation::Delete{id:BALANCED_ID.into()},&validator),Err(Error::ProfileInUse));
        let c=change(&r,Operation::Assign{tv:id(100),profile:None});
        r=c.next;
        assert_eq!(r.effective(&id(100)),Some(&policy("custom")));
        assert_eq!(r.effective(&id(101)),Some(&policy("aggressive")));
        r=change(&r,Operation::Assign{tv:id(101),profile:None}).next;
        r=change(&r,Operation::Delete{id:BALANCED_ID.into()}).next;
        assert!(r.profile(BALANCED_ID).is_none());
        assert_eq!(Registry::from_value(&r.to_value(),&validator).unwrap(),r);
    }
    #[test]
    fn cas_noop_rejections_and_limits() {
        let r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![])],&validator).unwrap();
        let old=r.to_value();
        let op=Operation::Update{id:BALANCED_ID.into(),name:"Balanced".into(),policy:policy("normal")};
        assert_eq!(r.plan(1,op.clone(),&validator),Err(Error::Conflict));
        let c=change(&r,op.clone());
        assert!(!c.changed);assert_eq!(c.next.revision(),0);
        assert_eq!(r.plan(0,Operation::Rename{id:BALANCED_ID.into(),name:"Aggressive".into()},&validator),Err(Error::DuplicateName));
        assert_eq!(r.plan(0,Operation::Rename{id:BALANCED_ID.into(),name:" bad".into()},&validator),Err(Error::InvalidName));
        assert_eq!(r.plan(0,Operation::Assign{tv:id(100),profile:Some("bad".into())},&validator),Err(Error::InvalidId));
        assert_eq!(r.plan(0,Operation::Assign{tv:id(100),profile:Some(id(999))},&validator),Err(Error::NotFound));
        assert_eq!(r.plan(0,Operation::Update{id:BALANCED_ID.into(),name:"Balanced".into(),policy:json!({"mode":"normal","statistics":false})},&validator),Err(Error::InvalidPolicy));
        assert_eq!(r.plan(0,Operation::Update{id:BALANCED_ID.into(),name:"Balanced".into(),policy:policy(&"x".repeat(MAX_POLICY_BYTES))},&validator),Err(Error::PolicySizeLimit));
        assert_eq!(r.to_value(),old);
        let mut max=old;
        max["revision"]=json!(u64::MAX);
        let r=Registry::from_value(&max,&validator).unwrap();
        assert_eq!(r.plan(u64::MAX,Operation::Rename{id:BALANCED_ID.into(),name:"New".into()},&validator),Err(Error::RevisionExhausted));
        assert!(!r.plan(u64::MAX,op,&validator).unwrap().changed);
    }
    #[test]
    fn migration_collisions_deduplicate_without_inferred_selection() {
        let old=|n,name:&str,mode:&str|LegacyProfile{id:id(n),name:name.into(),policy:policy(mode)};
        let r=Registry::bootstrap(templates(),vec![
            legacy(101,false,vec![old(201,"Evening","aggressive"),old(202,"Balanced","custom")]),
            legacy(100,true,vec![old(200,"Evening","normal"),old(203,"Balanced","normal"),old(204,"Evening","normal")])
        ],&validator).unwrap();
        // Sorted TV IDs determine stable collision suffix; templates survive.
        assert_eq!(r.profiles().count(),6);
        assert_eq!(r.profile(&id(200)).unwrap().name(),"Evening");
        assert_eq!(r.profile(&id(201)).unwrap().name(),"Evening (2)");
        assert_eq!(r.profile(&id(202)).unwrap().name(),"Balanced (2)");
        assert!(r.profile(&id(203)).is_none()&&r.profile(&id(204)).is_none());
        assert!(r.tv_ids().all(|tv|r.tv(tv).unwrap().selected().is_none()));
        assert_eq!(r.effective(&id(100)),Some(&policy("custom")));
    }
    #[test]
    fn migration_maximum_preserved_and_canonical_validation() {
        let legacy=(0..MAX_TVS).map(|i| legacy(100+i,i%2==0,
            (0..MAX_LEGACY_PROFILES_PER_TV).map(|j|LegacyProfile{
                id:id(1000+i*MAX_LEGACY_PROFILES_PER_TV+j),name:format!("TV {i} preset {j}"),policy:policy("normal")
            }).collect())).collect();
        let r=Registry::bootstrap(templates(),legacy,&validator).unwrap();
        assert_eq!(r.profiles().count(),MAX_PROFILES);
        assert_eq!(r.tv_ids().count(),MAX_TVS);
        assert_eq!(Registry::from_value(&r.to_value(),&validator).unwrap(),r);
        assert_eq!(r.plan(0,Operation::Create{id:id(9999),name:"Overflow".into(),policy:policy("normal")},&validator),Err(Error::ProfileLimit));
        assert_eq!(r.plan(0,Operation::RegisterTv{id:id(9999),custom:policy("normal"),statistics:false},&validator),Err(Error::TvLimit));
        let mut corrupted=r.to_value();
        corrupted["tvs"][0]["selected"]=json!(id(9999));
        assert_eq!(Registry::from_value(&corrupted,&validator),Err(Error::InvalidData));
        let mut corrupted=r.to_value();
        corrupted["profiles"][0]["extra"]=json!(true);
        assert_eq!(Registry::from_value(&corrupted,&validator),Err(Error::InvalidData));
        let mut corrupted=r.to_value();
        corrupted["templates_seeded"]=json!(false);
        assert_eq!(Registry::from_value(&corrupted,&validator),Err(Error::InvalidData));
    }
    #[test]
    fn collision_suffix_is_not_an_original_name_and_utf8_stays_valid() {
        let long="\u{1f4fa}".repeat(16);
        let old=|n,name:&str,mode:&str|LegacyProfile{id:id(n),name:name.into(),policy:policy(mode)};
        let r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![
            old(201,"Evening","normal"),old(202,"Evening","aggressive"),
            old(203,"Evening (2)","aggressive"),
            old(204,&long,"normal"),old(205,&long,"aggressive"),
        ])],&validator).unwrap();
        assert_eq!(r.profiles().count(),8);
        assert_eq!(r.profile(&id(202)).unwrap().name(),"Evening (2)");
        // The real user-provided "Evening (2)" was a separate name,
        // despite having the same policy as the generated collision.
        assert_eq!(r.profile(&id(203)).unwrap().name(),"Evening (2) (2)");
        assert_eq!(r.profile(&id(204)).unwrap().name(),long);
        let suffix=r.profile(&id(205)).unwrap().name();
        assert!(suffix.ends_with(" (2)")&&suffix.len()<=MAX_NAME_BYTES);
        assert!(check_name(suffix).is_ok());
    }
    #[test]
    fn reserved_custom_and_case_insensitive_names_migrate_then_rename_atomically() {
        let old=|n,name:&str,mode:&str|LegacyProfile{id:id(n),name:name.into(),policy:policy(mode)};
        let r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![
            old(201,"Custom","normal"),old(202,"custom","normal"),
            old(203,"custom","normal"),old(204,"BALANCED","normal"),
            old(205,"Đêm","aggressive"),old(206,"đêm","aggressive"),
        ])],&validator).unwrap();
        assert_eq!(r.profile(&id(201)).unwrap().name(),"Custom (2)");
        assert_eq!(r.profile(&id(202)).unwrap().name(),"custom (3)");
        assert!(r.profile(&id(203)).is_none());
        assert_eq!(r.profile(&id(204)).unwrap().name(),"BALANCED (2)");
        assert_eq!(r.profile(&id(205)).unwrap().name(),"Đêm");
        assert_eq!(r.profile(&id(206)).unwrap().name(),"đêm (2)");
        assert_eq!(r.plan(0,Operation::Create{id:id(999),name:"CuStOm".into(),policy:policy("normal")},&validator),Err(Error::InvalidName));
        assert_eq!(r.plan(0,Operation::Rename{id:AGGRESSIVE_ID.into(),name:"balanced".into()},&validator),Err(Error::DuplicateName));
        assert_eq!(r.plan(0,Operation::Rename{id:AGGRESSIVE_ID.into(),name:"đÊM".into()},&validator),Err(Error::DuplicateName));
        // Both fields saved together; case-only rename of own record allowed.
        let r=change(&r,Operation::Assign{tv:id(100),profile:Some(BALANCED_ID.into())}).next;
        let c=change(&r,Operation::Update{id:BALANCED_ID.into(),name:"BALANCED".into(),policy:policy("aggressive")});
        assert_eq!(c.next.revision(),r.revision()+1);
        assert_eq!(c.next.profile(BALANCED_ID).unwrap().name(),"BALANCED");
        assert_eq!(c.next.effective(&id(100)),Some(&policy("aggressive")));
        assert_eq!(c.behavior_changed,BTreeSet::from([id(100)]));
        let mut corrupt=c.next.to_value();
        corrupt["profiles"][0]["name"]=json!("custom");
        assert_eq!(Registry::from_value(&corrupt,&validator),Err(Error::InvalidName));
    }
    #[test]
    fn aggregate_registry_limit_is_all_or_error() {
        let pad=|v:&Value| exact_keys(v,&["blob"]).then_some(v.clone());
        let policy=json!({"blob":"x".repeat(4000)});
        assert!(serde_json::to_vec(&policy).unwrap().len()<=MAX_POLICY_BYTES);
        let templates=Templates{balanced:policy.clone(),aggressive:policy.clone(),monitor_only:policy.clone()};
        let legacy=(0..MAX_TVS).map(|i|LegacyTv{
            id:id(100+i),custom:policy.clone(),statistics:false,
            profiles:(0..MAX_LEGACY_PROFILES_PER_TV).map(|j|LegacyProfile{
                id:id(1000+i*MAX_LEGACY_PROFILES_PER_TV+j),
                name:format!("TV {i} preset {j}"),policy:policy.clone()
            }).collect()
        }).collect();
        assert_eq!(Registry::bootstrap(templates,legacy,&pad),Err(Error::RegistrySizeLimit));
    }
    #[test]
    fn startup_reconcile_retains_inactive_and_never_reimports_old_existing_sidecar() {
        let r=Registry::bootstrap(templates(),vec![legacy(100,true,vec![]),legacy(101,false,vec![])],&validator).unwrap();
        let r=change(&r,Operation::Assign{tv:id(100),profile:Some(BALANCED_ID.into())}).next;
        let c=r.reconcile_configured(&[
            LegacyTv{id:id(101),custom:json!({"stale":"invalid"}),statistics:true,profiles:vec![]},
            legacy(102,true,vec![LegacyProfile{id:id(200),name:"Balanced".into(),policy:policy("custom")}]),
            legacy(103,false,vec![]),
        ],&validator).unwrap();
        assert_eq!(c.next.revision(),r.revision()+1);
        assert_eq!(c.changed_tvs,BTreeSet::from([id(102),id(103)]));
        assert!(c.behavior_changed.is_empty());
        assert_eq!(c.next.tv(&id(100)).unwrap().selected(),Some(BALANCED_ID));
        assert_eq!(c.next.attached_count(BALANCED_ID),1); // retained inactive reference
        assert!(!c.next.tv(&id(101)).unwrap().statistics());
        assert_eq!(c.next.effective(&id(101)),Some(&policy("custom")));
        assert_eq!(c.next.tv(&id(102)).unwrap().selected(),None);
        assert_eq!(c.next.profile(&id(200)).unwrap().name(),"Balanced (2)");
        let c2=c.next.reconcile_configured(&[legacy(102,false,vec![]),legacy(103,true,vec![])],&validator).unwrap();
        assert!(!c2.changed);assert_eq!(c2.next,c.next);
    }
    #[test]
    fn equal_effective_assignment_changes_ref_without_audio_policy_change() {
        let r=Registry::bootstrap(templates(),vec![LegacyTv{id:id(100),custom:policy("normal"),statistics:true,profiles:vec![]}],&validator).unwrap();
        let c=change(&r,Operation::Assign{tv:id(100),profile:Some(BALANCED_ID.into())});
        assert!(c.changed);
        assert_eq!(c.changed_tvs,BTreeSet::from([id(100)]));
        assert!(c.behavior_changed.is_empty());
        let c=change(&c.next,Operation::SetStatistics{tv:id(100),enabled:false});
        assert_eq!(c.changed_tvs,BTreeSet::from([id(100)]));
        assert!(c.behavior_changed.is_empty());
        assert!(!c.next.tv(&id(100)).unwrap().statistics());
    }
}
