// SPDX-License-Identifier: GPL-3.0-or-later
//! On-demand assessment of published Core state. It is never a command
//! admission test and does not evaluate Player's mutable private state.
//! Existing automatic actions continue independently of this read.
use serde_json::{json, Value};

fn blocked(reason: &'static str) -> Value {
    json!({"state":"blocked","reason":reason})
}
fn additional(reason: &'static str) -> Value {
    json!({"state":"additional_checks","reason":reason})
}
fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).filter(|v|v.is_finite())
}
fn check(reason: Option<&'static str>, remaining: &'static str) -> Value {
    reason.map(blocked).unwrap_or_else(||additional(remaining))
}
pub(super) fn snapshot(s: &Value) -> Value {
    let p=&s["policy_overrides"];
    let base=match s["connection"].as_str() {
        Some("disconnected")=>Some("disconnected"),
        Some("connected") if p["controller_mode"]=="passive"=>Some("passive"),
        _=>None,
    };
    // Without a confirmed connected snapshot do not infer any other guard.
    if s["connection"]!="connected" {
        let decision=check(base,"internal_guards");
        return json!({"schema":1,"actions":{"skip_ad":decision.clone(),"mute":decision.clone(),"restore_audio":decision.clone(),"skip_segment":decision.clone(),"autoplay":decision}});
    }
    let paused=s.get("_automation_snooze").is_some() && super::snooze::status(s)["active"]==true;
    let pending=s["command_pending"]==true;
    let pending_nonnav=pending && !matches!(s["command_action"].as_str(),Some("previous"|"next"|"play_video"));
    let shared=p["controller_mode"]=="cooperative" && number(&s["controller_count"]).is_some_and(|n|n>1.);
    let mode=super::player::auto_mute_mode(p);
    let audio_known=s["mute_known"]==true && s["muted"].is_boolean()
        && number(&s["volume"]).is_some_and(|n|(0. ..=100.).contains(&n));
    let skip=base.or(if paused {Some("snoozed")} else if p["skip_ads"]=="0" {Some("disabled")}
        else if pending_nonnav {Some("manual_pending")} else if s["ad_active"]==false {Some("no_ad")}
        else if s["ad_can_skip"]==false {Some("skip_unavailable")} else {None});
    let mute=base.or(if paused {Some("snoozed")} else if mode=="off" {Some("disabled")}
        else if pending_nonnav {Some("manual_pending")} else if shared {Some("shared_controller")}
        else if audio_known && s["muted"]==true {Some("already_muted")} else if !audio_known {Some("audio_unknown")}
        else if s["ad_active"]==false && mode=="normal" {Some("no_ad")} else {None});
    // Snooze must NOT suppress previously owned recovery.
    let restore=base.or(if pending_nonnav {Some("manual_pending")} else if shared {Some("shared_controller")}
        else if audio_known && s["muted"]==false {Some("not_muted")} else if !audio_known {Some("audio_unknown")} else {None});
    let segment=base.or(if paused {Some("snoozed")} else if p["skip_sponsorblock"]=="0" {Some("disabled")}
        else if pending {Some("manual_pending")} else if s["ad_active"]==true {Some("ad_active")}
        else if s["position_known"]==false {Some("position_unknown")}
        else if s["segment_fetch_status"]=="empty" {Some("no_segments")} else {None});
    let already_matches=(p["auto_play"]=="1" && s["autoplay"]=="ENABLED") || (p["auto_play"]=="0" && s["autoplay"]=="DISABLED");
    // Turning the autoplay preference off can still require sending the
    // actual DISABLED command, so it is not a blanket disabled condition.
    let autoplay=base.or(if paused {Some("snoozed")} else if pending {Some("manual_pending")}
        else if shared {Some("shared_controller")} else if s["ad_active"]==true {Some("ad_active")}
        else if already_matches {Some("already_matches")} else {None});
    json!({"schema":1,"actions":{
        "skip_ad":check(skip,"internal_guards"),"mute":check(mute,"internal_guards"),
        "restore_audio":check(restore,"ownership_required"),"skip_segment":check(segment,"internal_guards"),
        "autoplay":check(autoplay,"internal_guards")
    }})
}
#[cfg(test)]
mod tests {
    use super::*;
    fn tv()->Value {json!({"connection":"connected","policy_overrides":{"controller_mode":"standard","auto_mute_mode":"aggressive","skip_ads":"1","skip_sponsorblock":"1","auto_play":"1"},
        "ad_active":true,"ad_can_skip":true,"mute_known":true,"muted":false,"volume":60,"position_known":true,"autoplay":"DISABLED","controller_count":1,"command_pending":false,
        "access_token":"private","screen_id":"private","video_id":"private"})}
    #[test] fn legacy_schedule_does_not_block_preview(){
        let s=tv();let expected=snapshot(&s);
        for legacy in [json!({"enabled":true,"windows":[{"days":127,"start":60,"end":120}]}),json!({"enabled":true,"windows":[]})] {
            let mut old=s.clone();old["policy_overrides"]["automation_schedule"]=legacy;
            assert_eq!(snapshot(&old),expected);
        }
    }
    #[test] fn no_confirmation_or_private_data() {
        let s=tv();let before=s.clone();let p=snapshot(&s);
        assert_eq!(s,before);assert_eq!(p["actions"]["skip_ad"],additional("internal_guards"));
        assert_eq!(p["actions"]["mute"],additional("internal_guards"));
        assert_eq!(p["actions"]["restore_audio"],blocked("not_muted"));
        assert!(!p.to_string().contains("private"));
        assert!(!p.to_string().contains("confirmed"));
        assert_eq!(p["actions"]["skip_segment"],blocked("ad_active"));
    }
    #[test] fn disconnected_passive_and_unknown() {
        let mut s=tv();s["connection"]=json!("disconnected");
        assert_eq!(snapshot(&s)["actions"]["skip_ad"],blocked("disconnected"));
        s["connection"]=json!(null);assert_eq!(snapshot(&s)["actions"]["mute"],additional("internal_guards"));
        s["connection"]=json!("connected");s["policy_overrides"]["controller_mode"]=json!("passive");
        for a in snapshot(&s)["actions"].as_object().unwrap().values(){assert_eq!(*a,blocked("passive"));}
    }
    #[test] fn shared_navigation_and_snooze_do_not_invent_owned_audio() {
        let mut s=tv();s["muted"]=json!(true);s["policy_overrides"]["controller_mode"]=json!("cooperative");s["controller_count"]=json!(2);
        assert_eq!(snapshot(&s)["actions"]["restore_audio"],blocked("shared_controller"));
        assert_eq!(snapshot(&s)["actions"]["skip_ad"],additional("internal_guards"));
        s["controller_count"]=json!(1);super::super::snooze::set(&mut s,"15m").unwrap();let before=s.clone();
        let p=snapshot(&s);assert_eq!(s,before);assert_eq!(p["actions"]["mute"],blocked("snoozed"));
        assert_eq!(p["actions"]["restore_audio"],additional("ownership_required"));
        super::super::snooze::set(&mut s,"off").unwrap();s["command_pending"]=json!(true);s["command_action"]=json!("next");
        assert_eq!(snapshot(&s)["actions"]["skip_ad"],additional("internal_guards"));
        assert_eq!(snapshot(&s)["actions"]["restore_audio"],additional("ownership_required"));
        assert_eq!(snapshot(&s)["actions"]["skip_segment"],blocked("manual_pending"));
        s["command_action"]=json!("volume");assert_eq!(snapshot(&s)["actions"]["skip_ad"],blocked("manual_pending"));
    }
    #[test] fn known_empty_and_matching_autoplay() {
        let mut s=tv();s["ad_active"]=json!(false);s["segment_fetch_status"]=json!("empty");s["policy_overrides"]["auto_play"]=json!("0");
        assert_eq!(snapshot(&s)["actions"]["skip_segment"],blocked("no_segments"));
        assert_eq!(snapshot(&s)["actions"]["autoplay"],blocked("already_matches"));
        s["autoplay"]=json!("ENABLED");assert_eq!(snapshot(&s)["actions"]["autoplay"],additional("internal_guards"));
        s["mute_known"]=json!(false);assert_eq!(snapshot(&s)["actions"]["restore_audio"],blocked("audio_unknown"));
    }
}
