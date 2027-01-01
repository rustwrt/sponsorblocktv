// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical shared profile behavior adapter. It deliberately excludes
//! identity, statistics consent/counters, per-TV schedule and runtime state.
use serde_json::{json,Value};
use super::{profile_projection::BEHAVIOR_KEYS,segment_modes::{self,Plan}};
#[cfg(test)]
use super::profile_registry::Templates;

pub(super) fn normalize(policy:&Value)->Option<Value>{
    let o=policy.as_object()?;
    if o.len()!=BEHAVIOR_KEYS.len()||BEHAVIOR_KEYS.iter().any(|k|!o.contains_key(*k)){return None}
    for k in BEHAVIOR_KEYS {
        let value=o.get(k)?.as_str()?;
        if !super::valid(k,value){return None}
    }
    let minimum=o.get("minimum_skip_length")?.as_str()?.parse::<u32>().ok()?;
    let plan=Plan::parse(o.get(segment_modes::KEY)?.as_str()?)?;
    let mut canonical=policy.clone();
    canonical["minimum_skip_length"]=json!(minimum.to_string());
    plan.write(&mut canonical);
    canonical.as_object_mut()?.remove("skip_categories");
    Some(canonical)
}

#[cfg(test)]
pub(super) fn from_effective(policy:&Value)->Option<Value>{
    let mut out=serde_json::Map::new();
    for k in BEHAVIOR_KEYS {out.insert(k.to_owned(),policy.get(k)?.clone());}
    normalize(&Value::Object(out))
}

/// Exact 8 canonical keys plus backward-compatible derived mirrors.
#[cfg(test)]
pub(super) fn with_mirrors(behavior:&Value)->Option<Value>{
    let mut p=normalize(behavior)?;
    let normal=p["auto_mute_mode"]=="normal";
    p["mute_ads"]=json!(if normal{"1"}else{"0"});
    let plan=Plan::parse(p[segment_modes::KEY].as_str()?)?;
    plan.write(&mut p);
    Some(p)
}

#[cfg(test)]
pub(super) fn templates()->Templates{
    let mut balanced=json!({"controller_mode":"cooperative","minimum_skip_length":"1",
        "skip_ads":"1","auto_mute_mode":"normal","early_audio_restore":"0",
        "auto_play":"1","skip_sponsorblock":"1"});
    Plan::legacy("sponsor").expect("fixed template").write(&mut balanced);
    balanced.as_object_mut().unwrap().remove("skip_categories");
    let mut aggressive=balanced.clone();
    aggressive["auto_mute_mode"]=json!("aggressive");
    let mut monitor_only=balanced.clone();
    for key in ["skip_ads","auto_play","skip_sponsorblock"]{monitor_only[key]=json!("0");}
    monitor_only["controller_mode"]=json!("passive");
    monitor_only["auto_mute_mode"]=json!("off");
    Templates{balanced,aggressive,monitor_only}
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test] fn template_and_projection_boundaries(){
        let t=templates();
        for p in [&t.balanced,&t.aggressive,&t.monitor_only]{
            assert_eq!(normalize(p).as_ref(),Some(p));
            let mirrored=with_mirrors(p).unwrap();
            assert_eq!(from_effective(&mirrored).as_ref(),Some(p));
            assert_eq!(mirrored["mute_ads"],if p["auto_mute_mode"]=="normal"{"1"}else{"0"});
            let mut extra=p.clone();extra["statistics"]=json!("1");assert!(normalize(&extra).is_none());
        }
        assert_eq!(t.balanced["controller_mode"],"cooperative");
        assert_eq!(t.aggressive["controller_mode"],"cooperative");
        assert_eq!(t.aggressive["early_audio_restore"],"0");
        assert_eq!(t.monitor_only["controller_mode"],"passive");
        assert_eq!(t.monitor_only["skip_ads"],"0");
        let mut p=t.balanced.clone();p["auto_mute_mode"]=json!(true);assert!(normalize(&p).is_none());
    }
}
