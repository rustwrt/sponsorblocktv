// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-TV policy projections and atomic settings/undo.
//! Only explicitly validated policy fields are saved. No scheduled commands.
use serde_json::{json,Value,Map};
#[cfg(test)]
use std::path::Path;
const PROFILE_KEYS:&[&str]=&["controller_mode","minimum_skip_length","skip_categories","segment_category_modes","auto_play","skip_ads","skip_sponsorblock","auto_mute_mode","early_audio_restore"];
const MAX_PROFILES:usize=8;
const PRESETS:[&str;3]=["balanced","aggressive","monitor"];
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
#[cfg(test)]
pub(super) enum Error { Invalid, Conflict, Busy, NotFound, PolicySize, ProfileLimit, RevisionExhausted, Storage }
fn profile_name(s:&str)->bool { !s.is_empty() && s.len()<=64 && s.trim_matches(|c:char|c.is_ascii_whitespace())==s && !s.chars().any(char::is_control) }
fn only_keys(o:&Map<String,Value>,keys:&[&str])->bool{o.len()==keys.len()&&keys.iter().all(|k|o.contains_key(*k))}
fn valid_profile_policy(p:&Value)->bool{
    let Some(o)=p.as_object() else{return false};
    let Some(raw)=p["segment_category_modes"].as_str() else{return false};
    let Some(plan)=super::segment_modes::Plan::parse(raw) else{return false};
    if raw!=plan.encode() || p["skip_categories"]!=plan.auto_categories(){return false}
    only_keys(o,PROFILE_KEYS) && o.iter().all(|(k,v)|v.as_str().is_some_and(|s|{
        super::valid(k,s) && (k!="minimum_skip_length"||s.parse::<u32>().is_ok_and(|n|n.to_string()==s)) && (k!="skip_categories"||s=="none"||{
            let mut seen=Vec::new();s.split(',').all(|c|{if seen.contains(&c){false}else{seen.push(c);true}})
        })
    }))
}
#[cfg(test)]
fn profile_snapshot(p:&Value)->Option<Value>{
    let mut out=Map::new();
    for k in PROFILE_KEYS {out.insert((*k).into(),p.get(*k)?.clone());}
    let out=Value::Object(out);valid_profile_policy(&out).then_some(out)
}
pub(super) fn valid_profiles(v:&Value)->bool{
    v.as_array().is_some_and(|a|a.len()<=MAX_PROFILES&&a.iter().enumerate().all(|(i,p)|{
        p.as_object().is_some_and(|o|only_keys(o,&["name","policies"])) &&
        p["name"].as_str().is_some_and(|n|profile_name(n)&&!a[..i].iter().any(|prev|prev["name"]==n)) &&
        valid_profile_policy(&p["policies"])
    }))
}
/// Legacy sidecars may still contain a removed automation schedule. Ignore it
/// entirely, including malformed legacy values; never gate playback by time.
pub(super) fn load_extras(_p:&mut Value,_saved:&Value){
    #[cfg(test)]
    if let Some(v)=_saved.get("tv_profiles"){if valid_profiles(v){_p["tv_profiles"]=v.clone();}}
}
fn revision(s:&Value)->u64{s["_settings_revision"].as_u64().unwrap_or(0)}
pub(super) fn revision_token(s:&Value,epoch:&str)->String{format!("{epoch}:{}",revision(s))}
pub(super) const AUDIO_BUSY_KEY:&str="_settings_audio_busy";
#[cfg(test)]
fn busy(s:&Value)->bool {["command_pending","auto_seek_pending","ad_skip_pending","ad_active"].iter().any(|k|s[*k]==true)}
pub(super) fn state(s:&Value,epoch:&str)->Value{
    let p=&s["policy_overrides"];
    let profiles=if valid_profiles(&p["tv_profiles"]){p["tv_profiles"].clone()}else{json!([])};
    json!({"revision":revision_token(s,epoch),"profiles":profiles,"presets":PRESETS,
      "undo_available":s["_settings_undo"]["expected"]==*p&&s["_settings_undo"]["previous"].is_object()})
}
pub(super) fn public_policy(p:&mut Value){
    if let Some(o)=p.as_object_mut(){o.remove("tv_profiles");o.remove("automation_schedule");}
}
// Redact only a PUBLIC snapshot, never the worker's live counter fields.
// The worker will refresh its visibility cache on its next loop; clearing
// live fields here could lose visibility after a rapid Off -> On transition.
pub(super) fn redact_disabled_statistics(s:&mut Value){
    if s["policy_overrides"]["statistics"]=="0"{
        for key in ["segment_stats","lifetime_stats","period_stats"]{s[key]=Value::Null;}
    }
}
pub(super) fn sanitize_legacy(s:&mut Value){
    // Never publish a removed legacy schedule, even if present in old state.
    if let Some(o)=s.as_object_mut(){for k in ["_settings_revision","_settings_undo","_settings_baseline",AUDIO_BUSY_KEY,"_profile_custom_undo","schedule","schedule_status"]{o.remove(k);}}
    if let Some(p)=s.get_mut("policy_overrides"){public_policy(p);}
    redact_disabled_statistics(s);
}
/// Save on disk first, then publish policy and one-level Undo atomically
/// under the existing per-device state mutex. No-op does not write flash.
#[cfg(test)]
pub(super) fn commit(s:&mut Value,path:&Path,next:Value,remember:bool)->Result<bool,Error>{
    let old=s["policy_overrides"].clone();
    if !old.is_object()||!next.is_object(){return Err(Error::Invalid)}
    if old==next{return Ok(false)}
    // Existing native policy readers use a 4096-byte maximum. Leave one
    // byte for their optional trailing newline; reject instead of truncating.
    if serde_json::to_vec(&next).map_err(|_|Error::Invalid)?.len()>4095{return Err(Error::PolicySize)}
    let rev=revision(s).checked_add(1).ok_or(Error::RevisionExhausted)?;
    super::save(path,&next).map_err(|_|Error::Storage)?;
    s["_settings_undo"]=if remember{json!({"previous":old,"expected":next.clone()})}else{Value::Null};
    let segment_changed=[super::segment_modes::KEY,"skip_categories","skip_sponsorblock","minimum_skip_length"]
        .iter().any(|k|old[*k]!=next[*k]);
    s["policy_overrides"]=next;
    if segment_changed{super::invalidate_segment_policy(s,super::segment_modes::KEY);}
    s["_settings_revision"]=json!(rev);
    Ok(true)
}
// Compare only the explicitly edited category, not an entire stale dialog.
// The existing live policy RPC holds the device mutex and runtime lease.
#[cfg(test)]
pub(super) fn set_category_delta(s:&mut Value,path:&Path,epoch:&str,raw:&str)->Result<bool,Error>{
    use super::segment_modes::{self,Mode,Plan};
    if raw.len()>96 || s["policy_ready"]!=true {return Err(Error::Invalid)}
    let mut fields=raw.split(':');
    let (Some(expected_epoch),Some(category),Some(expected),Some(desired))=(fields.next(),fields.next(),fields.next(),fields.next())else{return Err(Error::Invalid)};
    if fields.next().is_some() || !segment_modes::CATEGORIES.contains(&category){return Err(Error::Invalid)}
    let expected=Mode::parse(expected).ok_or(Error::Invalid)?;
    let desired=Mode::parse(desired).ok_or(Error::Invalid)?;
    if expected_epoch!=epoch || s["policy_overrides"]["skip_sponsorblock"]!="1"{return Err(Error::Conflict)}
    let mut next=s["policy_overrides"].clone();
    let mut plan=next[segment_modes::KEY].as_str().and_then(Plan::parse).ok_or(Error::Invalid)?;
    let actual=plan.mode(category);
    if actual==desired{return Ok(false)}
    if actual!=expected{return Err(Error::Conflict)}
    plan.set_mode(category,desired).ok_or(Error::Invalid)?;
    plan.write(&mut next);
    commit(s,path,next,true)
}

#[cfg(test)]
pub(super) fn mutate(s:&mut Value,path:&Path,epoch:&str,params:&Map<String,Value>)->Result<bool,Error>{
    if params.get("revision").and_then(Value::as_str)!=Some(revision_token(s,epoch).as_str()){return Err(Error::Conflict)}
    let action=params.get("action").and_then(Value::as_str).ok_or(Error::Invalid)?;
    if busy(s){return Err(Error::Busy)}
    // Batch policy changes must not disturb audio while the receiver is muted
    // or a live receiver's actual mute state is unknown.
    if matches!(action,"undo"|"reset"|"profile.apply"|"preset.apply") &&
        (s[AUDIO_BUSY_KEY]==true || s["muted"]==true || (s["connection"]=="connected" && s["mute_known"]!=true)){
        return Err(Error::Busy)
    }
    let mut next=s["policy_overrides"].clone();
    if !next.is_object(){return Err(Error::Invalid)}
    match action {
        "undo"=>{
            if !only_keys(params,&["id","revision","action"]){return Err(Error::Invalid)}
            if s["_settings_undo"]["expected"]!=next || !s["_settings_undo"]["previous"].is_object(){return Err(Error::Conflict)}
            let previous=s["_settings_undo"]["previous"].clone();
            return commit(s,path,previous,false)
        }
        "reset"=>{
            if !only_keys(params,&["id","revision","action"]){return Err(Error::Invalid)}
            let base=profile_snapshot(&s["_settings_baseline"]).ok_or(Error::Invalid)?;
            // Reset the per-TV automation controls to resolved global/device defaults;
            // keep statistics consent, profile presets, pairing, names, offsets.
            for (k,v) in base.as_object().unwrap(){next[k]=v.clone();}
            let mode=next["auto_mute_mode"].as_str().ok_or(Error::Invalid)?.to_owned();
            super::synchronize_audio_policy(&mut next,"auto_mute_mode",&mode);
        }
        "preset.apply"=>{
            if !only_keys(params,&["id","revision","action","preset"]){return Err(Error::Invalid)}
            let preset=params.get("preset").and_then(Value::as_str).filter(|v|PRESETS.contains(v)).ok_or(Error::Invalid)?;
            // Presets only change automation intent; retain category choices,
            // offset, statistics consent, pairing and saved profiles.
            let (controller,mute,skip)=match preset{
                "balanced"=>("cooperative","normal","1"),
                "aggressive"=>("cooperative","aggressive","1"),
                "monitor"=>("passive","off","0"),
                _=>return Err(Error::Invalid),
            };
            next["controller_mode"]=json!(controller);
            next["auto_mute_mode"]=json!(mute);
            next["early_audio_restore"]=json!("0"); // risky opt-in is never enabled by a preset
            next["skip_ads"]=json!(skip);
            next["skip_sponsorblock"]=json!(skip);
            super::synchronize_audio_policy(&mut next,"auto_mute_mode",mute);
            profile_snapshot(&next).ok_or(Error::Invalid)?;
        }
        "profile.save"|"profile.apply"|"profile.delete"=>{
            if !only_keys(params,&["id","revision","action","name"]){return Err(Error::Invalid)}
            let name=params.get("name").and_then(Value::as_str).filter(|v|profile_name(v)).ok_or(Error::Invalid)?;
            let mut profiles=match next.get("tv_profiles"){None=>Vec::new(),Some(v) if valid_profiles(v)=>v.as_array().unwrap().clone(),_=>return Err(Error::Invalid)};
            let index=profiles.iter().position(|p|p["name"]==name);
            match action {
                "profile.save"=>{
                    if index.is_some(){return Err(Error::Conflict)} // never silently overwrite
                    if profiles.len()>=MAX_PROFILES{return Err(Error::ProfileLimit)}
                    let policy=profile_snapshot(&next).ok_or(Error::Invalid)?;
                    profiles.push(json!({"name":name,"policies":policy}));
                }
                "profile.apply"=>{
                    let policy=&profiles[index.ok_or(Error::NotFound)?]["policies"];
                    for (k,v) in policy.as_object().ok_or(Error::Invalid)?{next[k]=v.clone();}
                    let mode=next["auto_mute_mode"].as_str().ok_or(Error::Invalid)?.to_owned();
                    super::synchronize_audio_policy(&mut next,"auto_mute_mode",&mode);
                }
                _=>{profiles.remove(index.ok_or(Error::NotFound)?);}
            }
            next["tv_profiles"]=Value::Array(profiles);
        }
        _=>return Err(Error::Invalid)
    }
    commit(s,path,next,true)
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn presets_are_typed_atomic_undoable_and_preserve_user_data(){
        let p=std::env::temp_dir().join(format!("sbtv-preset-test-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let mut base=super::super::resolve_policy(&json!({}),&json!({}),&json!({})).unwrap();
        base["statistics"]=json!("1");base["auto_play"]=json!("0");base["early_audio_restore"]=json!("1");
        base["automation_schedule"]=json!({"enabled":true,"windows":[{"days":127,"start":60,"end":120}]});
        base["tv_profiles"]=json!([]);
        let mut s=json!({"policy_overrides":base,"_settings_baseline":base,"connection":"connected","muted":false,"mute_known":true});
        assert_eq!(state(&s,"epoch")["presets"],json!(PRESETS));
        let mut request=json!({"id":"tv","revision":revision_token(&s,"epoch"),"action":"preset.apply","preset":"unknown"});
        let before=s.clone();assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Err(Error::Invalid));assert_eq!(s,before);assert!(!p.exists());
        request["preset"]=json!("aggressive");s["muted"]=json!(true);assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Err(Error::Busy));s["muted"]=json!(false);
        assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Ok(true));
        let q=&s["policy_overrides"];assert_eq!(q["auto_mute_mode"],"aggressive");assert_eq!(q["mute_ads"],"0");assert_eq!(q["early_audio_restore"],"0");
        for k in ["skip_categories","segment_category_modes","minimum_skip_length","automation_schedule","statistics","tv_profiles","auto_play"]{assert_eq!(q[k],base[k]);}
        assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Err(Error::Conflict));
        request["revision"]=json!(revision_token(&s,"epoch"));request["preset"]=json!("monitor");assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Ok(true));assert_eq!(s["policy_overrides"]["controller_mode"],"passive");assert_eq!(s["policy_overrides"]["skip_ads"],"0");
        let undo=json!({"id":"tv","revision":revision_token(&s,"epoch"),"action":"undo"});assert_eq!(mutate(&mut s,&p,"epoch",undo.as_object().unwrap()),Ok(true));assert_eq!(s["policy_overrides"]["auto_mute_mode"],"aggressive");
        request["revision"]=json!(revision_token(&s,"epoch"));request["preset"]=json!("balanced");assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Ok(true));assert_eq!(s["policy_overrides"]["auto_mute_mode"],"normal");assert_eq!(s["policy_overrides"]["skip_sponsorblock"],"1");let _=std::fs::remove_file(p);
    }
    #[test]fn legacy_schedule_never_loads_or_appears_in_public_settings(){
        for old in [json!({"enabled":true,"windows":[{"days":127,"start":60,"end":120}]}),json!("invalid")] {
            let mut p=json!({"skip_ads":"1"});
            load_extras(&mut p,&json!({"automation_schedule":old}));
            assert!(p.get("automation_schedule").is_none());
            let mut s=json!({"policy_overrides":{"automation_schedule":old},"schedule":{"paused":true},"schedule_status":{"enabled":true}});
            let view=state(&s,"epoch");
            assert!(view.get("schedule").is_none()&&view.get("schedule_status").is_none());
            sanitize_legacy(&mut s);
            assert!(s.get("schedule").is_none()&&s.get("schedule_status").is_none());
            assert!(s["policy_overrides"].get("automation_schedule").is_none());
        }
    }
    #[test]fn removed_schedule_mutation_rejects_without_write(){
        let path=std::env::temp_dir().join(format!("sbtv-no-schedule-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let mut s=json!({"policy_overrides":{"skip_ads":"1"}});
        let req=json!({"id":"tv","revision":"e:0","action":"schedule","schedule":{"enabled":true,"windows":[{"days":1,"start":60,"end":120}]}});
        let before=s.clone();
        assert_eq!(mutate(&mut s,&path,"e",req.as_object().unwrap()),Err(Error::Invalid));
        assert_eq!(s,before);assert!(!path.exists());
    }
    #[test]fn persisted_policy_byte_boundary_and_revision_overflow_fail_closed(){
        let path=std::env::temp_dir().join(format!("sbtv-settings-limit-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let mut s=json!({"policy_overrides":{"padding":""}});
        let padding_len=4095-serde_json::to_vec(&s["policy_overrides"]).unwrap().len();
        let exact=json!({"padding":"x".repeat(padding_len)});
        assert_eq!(serde_json::to_vec(&exact).unwrap().len(),4095);
        assert_eq!(commit(&mut s,&path,exact.clone(),true),Ok(true));
        let bytes=std::fs::read(&path).unwrap();
        let before=s.clone();
        assert_eq!(commit(&mut s,&path,exact,true),Ok(false));
        let too_long=json!({"padding":"x".repeat(padding_len+1)});
        assert_eq!(serde_json::to_vec(&too_long).unwrap().len(),4096);
        assert_eq!(commit(&mut s,&path,too_long,true),Err(Error::PolicySize));
        assert_eq!(s,before);
        assert_eq!(std::fs::read(&path).unwrap(),bytes);
        s["_settings_revision"]=json!(u64::MAX);
        let before=s.clone();
        assert_eq!(commit(&mut s,&path,json!({"padding":"different"}),true),Err(Error::RevisionExhausted));
        assert_eq!(s,before);
        assert_eq!(std::fs::read(&path).unwrap(),bytes);
        let _=std::fs::remove_file(path);
    }
    #[test]fn revisions_undo_after_atomic_write_and_no_blind_overwrite(){
        let p=std::env::temp_dir().join(format!("sbtv-settings-test-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let mut s=json!({"policy_overrides":{"skip_ads":"1"}});
        assert_eq!(commit(&mut s,&p,json!({"skip_ads":"0"}),true),Ok(true));
        let token=revision_token(&s,"epoch");assert_eq!(token,"epoch:1");
        let wrong=json!({"id":"test","revision":"other:1","action":"undo"});
        assert_eq!(mutate(&mut s,&p,"epoch",wrong.as_object().unwrap()),Err(Error::Conflict));
        let request=json!({"id":"test","revision":token,"action":"undo"});
        assert_eq!(mutate(&mut s,&p,"epoch",request.as_object().unwrap()),Ok(true));
        assert_eq!(s["policy_overrides"]["skip_ads"],"1");
        assert!(s["_segment_policy_epoch"].is_null());
        assert!(!state(&s,"epoch")["undo_available"].as_bool().unwrap());
        let _=std::fs::remove_file(p);
    }
    #[test]fn category_delta_merges_only_touched_field_and_fences_conflicts(){
        use super::super::segment_modes::{Plan,Mode};
        let path=std::env::temp_dir().join(format!("sbtv-category-delta-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let mut p=super::super::resolve_policy(&json!({}),&json!({}),&json!({})).unwrap();
        p["skip_sponsorblock"]=json!("1");
        Plan::legacy("sponsor").unwrap().write(&mut p);
        let mut s=json!({"policy_ready":true,"policy_overrides":p,"segments":[{"start":1,"end":2}]});
        let epoch="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let set=|s:&mut Value,category:&str,expected:&str,desired:&str|
            set_category_delta(s,&path,epoch,&format!("{epoch}:{category}:{expected}:{desired}"));
        assert_eq!(set(&mut s,"intro","ignore","mark"),Ok(true));
        assert_eq!(set(&mut s,"sponsor","auto","ignore"),Ok(true));
        let plan=Plan::from_policy(&s["policy_overrides"]);
        assert_eq!(plan.mode("intro"),Mode::Mark);
        assert_eq!(plan.mode("sponsor"),Mode::Ignore);
        assert_eq!(s["policy_overrides"]["skip_categories"],"none");
        assert_eq!(s["_settings_revision"],2);
        assert_eq!(s["_segment_policy_epoch"],2);
        assert_eq!(s["segments"],json!([]));
        let previous=s.clone();let bytes=std::fs::read(&path).unwrap();
        assert_eq!(set(&mut s,"intro","ignore","auto"),Err(Error::Conflict));
        assert_eq!(set(&mut s,"intro","ignore","mark"),Ok(false));
        assert_eq!(set(&mut s,"future","ignore","mark"),Err(Error::Invalid));
        assert_eq!(set_category_delta(&mut s,&path,"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:intro:mark:auto"),Err(Error::Conflict));
        assert_eq!(s,previous);assert_eq!(std::fs::read(&path).unwrap(),bytes);
        let undo=json!({"id":"dev","revision":revision_token(&s,epoch),"action":"undo"});
        assert_eq!(mutate(&mut s,&path,epoch,undo.as_object().unwrap()),Ok(true));
        assert_eq!(Plan::from_policy(&s["policy_overrides"]).mode("intro"),Mode::Mark);
        assert_eq!(Plan::from_policy(&s["policy_overrides"]).mode("sponsor"),Mode::Auto);
        let _=std::fs::remove_file(path);
    }
    #[test]fn profile_workflow_and_reset_preserve_stats_and_no_flash_on_failure(){
        let path=std::env::temp_dir().join(format!("sbtv-settings-profile-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let base=super::super::resolve_policy(&json!({}),&json!({}),&json!({})).unwrap();
        let mut p=base.clone();p["statistics"]=json!("1");p["skip_ads"]=json!("0");
        let mut marked=super::super::segment_modes::Plan::from_policy(&p).as_typed();
        marked["intro"]=json!("mark");
        super::super::segment_modes::Plan::typed(&marked).unwrap().write(&mut p);
        let mut s=json!({"policy_overrides":p,"_settings_baseline":base});
        let apply=|s:&mut Value,action:&str,name:Option<&str>|{
            let mut r=json!({"id":"dev","revision":revision_token(s,"e"),"action":action});
            if let Some(n)=name{r["name"]=json!(n);}
            mutate(s,&path,"e",r.as_object().unwrap())
        };
        assert_eq!(apply(&mut s,"profile.save",Some("Evening")),Ok(true));
        assert_eq!(apply(&mut s,"profile.save",Some("Evening")),Err(Error::Conflict));
        s["connection"]=json!("connected");s["mute_known"]=json!(false);
        assert_eq!(apply(&mut s,"reset",None),Err(Error::Busy));
        s["mute_known"]=json!(true);s["muted"]=json!(true);
        assert_eq!(apply(&mut s,"profile.apply",Some("Evening")),Err(Error::Busy));
        s["muted"]=json!(false);
        assert_eq!(apply(&mut s,"reset",None),Ok(true));assert_eq!(s["policy_overrides"]["statistics"],"1");
        assert_eq!(s["policy_overrides"]["skip_ads"],"1");
        assert_eq!(super::super::segment_modes::Plan::from_policy(&s["policy_overrides"]).mode("intro"),super::super::segment_modes::Mode::Ignore);
        assert_eq!(s["_segment_policy_epoch"],1);
        assert_eq!(apply(&mut s,"profile.apply",Some("Evening")),Ok(true));assert_eq!(s["policy_overrides"]["skip_ads"],"0");
        assert_eq!(super::super::segment_modes::Plan::from_policy(&s["policy_overrides"]).mode("intro"),super::super::segment_modes::Mode::Mark);
        assert_eq!(s["policy_overrides"]["skip_categories"],"sponsor");
        assert_eq!(s["_segment_policy_epoch"],2);
        assert_eq!(apply(&mut s,"undo",None),Ok(true));
        assert_eq!(super::super::segment_modes::Plan::from_policy(&s["policy_overrides"]).mode("intro"),super::super::segment_modes::Mode::Ignore);
        assert_eq!(s["_segment_policy_epoch"],3);
        assert_eq!(apply(&mut s,"profile.apply",Some("Evening")),Ok(true));
        assert_eq!(super::super::segment_modes::Plan::from_policy(&s["policy_overrides"]).mode("intro"),super::super::segment_modes::Mode::Mark);
        assert_eq!(s["_segment_policy_epoch"],4);
        let mut new=s["policy_overrides"].clone();new["skip_ads"]=json!("1");
        let before=s.clone();
        assert_eq!(commit(&mut s,&path.join("invalid-child"),new,true),Err(Error::Storage));assert_eq!(s,before);
        let _=std::fs::remove_file(path);
    }

}
