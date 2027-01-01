// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure state projection for atomic shared-profile transactions. Do not call
//! on a live state outside the transaction's stable-order worker locks. This
//! module does not persist anything, call workers, perform IPC, or issue a
//! command. Caller stages ALL affected devices, commits the registry once,
//! publishes every staged next state while locks are held, then runs the
//! existing segment-invalidation hook exactly ONCE for each segment_changed
//! device before releasing any locks. The stage preflights its increment but
//! must NOT increment the segment epoch or invalidate segment state itself.
use serde_json::{json, Map, Value};

pub const BEHAVIOR_KEYS: [&str; 8] = [
    "controller_mode", "minimum_skip_length", "segment_category_modes",
    "auto_play", "skip_ads", "skip_sponsorblock", "auto_mute_mode",
    "early_audio_restore",
];
const MIRROR_KEYS: [&str; 2] = ["mute_ads", "skip_categories"];
const SEGMENT_KEYS: [&str; 4] = [
    "minimum_skip_length", "segment_category_modes", "skip_categories", "skip_sponsorblock",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectionError { Busy, Conflict, InvalidPolicy, InvalidState, RevisionExhausted }

/// `None` is explicitly unaffected: e.g. an unrelated Custom TV on a shared
/// profile edit. The transaction planner, not this module, determines linkage
/// from the planned canonical registry while holding admission serialization.
#[derive(Clone, Copy)]
pub struct Desired<'a> {
    pub behavior: &'a Value,
    pub statistics: bool,
    pub expected_settings_revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Staged {
    pub next: Value,
    pub changed: bool,
    pub segment_changed: bool,
}

fn unchanged(prior: &Value) -> Staged {
    Staged { next: prior.clone(), changed: false, segment_changed: false }
}

fn counter(state: &Map<String, Value>, key: &str) -> Result<u64, ProjectionError> {
    match state.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(v) => v.as_u64().ok_or(ProjectionError::InvalidState),
    }
}

/// Require actual safe audio evidence. A missing/non-boolean private audio
/// marker is not a proof of safety; wait for the worker to publish it. A
/// disconnected TV may lack a fresh volume sample, but still must not be
/// publicly muted or have outstanding ownership/restore indicated by the
/// private marker. Malformed busy flags are not silently treated as false.
pub(super) fn busy(s: &Map<String, Value>) -> bool {
    if s.get("_settings_audio_busy").and_then(Value::as_bool) != Some(false) {
        return true;
    }
    for key in ["command_pending", "auto_seek_pending", "ad_skip_pending", "ad_active"] {
        match s.get(key) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => (),
            _ => return true,
        }
    }
    match s.get("muted") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => (),
        _ => return true,
    }
    match s.get("connection").and_then(Value::as_str) {
        Some("connected") => s.get("mute_known").and_then(Value::as_bool) != Some(true)
            || s.get("muted").and_then(Value::as_bool) != Some(false),
        Some("disconnected") => false,
        _ => true,
    }
}

/// `canonicalize` is the integrator's existing behavior/segment validator.
/// It receives the EXACT eight behavior keys, no derived or other fields,
/// and returns all eight canonical values plus the two DERIVED mirror keys
/// (`mute_ads`, `skip_categories`). It must derive both mirrors using actual
/// Core policy semantics, including the canonical segment plan. Never accept
/// a client-supplied legacy mirror as authoritative. The helper accepts a
/// complete input with optional mirror fields for registry compatibility but
/// strips them before validation. Unknown fields are rejected, not copied.
fn canonical_projection(
    input: &Value,
    canonicalize: &impl Fn(&Value) -> Option<Value>,
) -> Result<Map<String, Value>, ProjectionError> {
    let m = input.as_object().ok_or(ProjectionError::InvalidPolicy)?;
    if !BEHAVIOR_KEYS.iter().all(|k| m.get(*k).is_some_and(|v| !v.is_null()))
        || m.keys().any(|k| !BEHAVIOR_KEYS.contains(&k.as_str()) && !MIRROR_KEYS.contains(&k.as_str())) {
        return Err(ProjectionError::InvalidPolicy);
    }
    let behavior = BEHAVIOR_KEYS.iter().map(|k| ((*k).to_owned(), m[*k].clone())).collect();
    let normalized = canonicalize(&Value::Object(behavior)).ok_or(ProjectionError::InvalidPolicy)?;
    let normalized = normalized.as_object().ok_or(ProjectionError::InvalidPolicy)?;
    if normalized.len() != BEHAVIOR_KEYS.len() + MIRROR_KEYS.len()
        || !BEHAVIOR_KEYS.iter().chain(MIRROR_KEYS.iter()).all(|k| normalized.get(*k).is_some_and(|v| !v.is_null()))
        || !matches!(normalized["mute_ads"].as_str(), Some("0" | "1"))
        || normalized["skip_categories"].as_str().is_none() {
        return Err(ProjectionError::InvalidPolicy);
    }
    Ok(normalized.clone())
}

/// Revision checks and changes are evaluated against the *actual locked*
/// state, not against the client's snapshot or a prior registry snapshot.
/// The existing `_settings_revision` and `_segment_policy_epoch` counters
/// default to zero when absent; overflow is fail-closed, not wrapping.
/// Only real changes bump revision; metadata-only and unrelated operations
/// never invalidate local undo or block on active audio. Consent remains a
/// per-TV field. The caller's ordinary stats visibility policy remains
/// responsible for redaction; this does not destroy stored statistics.
pub fn stage_projection(
    prior: &Value,
    desired: Option<Desired<'_>>,
    canonicalize: &impl Fn(&Value) -> Option<Value>,
) -> Result<Staged, ProjectionError> {
    let Some(desired) = desired else { return Ok(unchanged(prior)); };
    let state = prior.as_object().ok_or(ProjectionError::InvalidState)?;
    let revision = counter(state, "_settings_revision")?;
    if revision != desired.expected_settings_revision { return Err(ProjectionError::Conflict); }
    let old_policy = state.get("policy_overrides").and_then(Value::as_object).ok_or(ProjectionError::InvalidState)?;
    let mut projected = canonical_projection(desired.behavior, canonicalize)?;
    // Consent is independent of playback behavior. Toggling it must not
    // wait for an audio restore. Compare the complete normalized behavior
    // (including its derived mirrors) before adding statistics consent.
    let behavior_changed = projected.iter().any(|(k, v)| old_policy.get(k) != Some(v));
    projected.insert("statistics".into(), json!(if desired.statistics { "1" } else { "0" }));
    let changed = behavior_changed || old_policy.get("statistics") != projected.get("statistics");
    if !changed { return Ok(unchanged(prior)); }
    if behavior_changed && busy(state) { return Err(ProjectionError::Busy); }

    let segment_changed = SEGMENT_KEYS.iter().any(|k| old_policy.get(*k) != projected.get(*k));
    let revision = revision.checked_add(1).ok_or(ProjectionError::RevisionExhausted)?;
    if segment_changed {
        // The existing segment hook increments this counter itself. Check
        // capacity now while staging, but leave the epoch untouched until
        // the hook runs exactly once, under the same transaction locks.
        counter(state, "_segment_policy_epoch")?.checked_add(1).ok_or(ProjectionError::RevisionExhausted)?;
    }

    let mut next = prior.clone();
    // Everything unrelated stays byte-for-byte equal in the Value (including
    // automation_schedule, whitelist, device pairing, runtime/stat counters,
    // snooze and existing user settings not part of the registry behavior).
    next["policy_overrides"].as_object_mut().ok_or(ProjectionError::InvalidState)?.extend(projected);
    let next_state = next.as_object_mut().ok_or(ProjectionError::InvalidState)?;
    next_state.insert("_settings_revision".into(), json!(revision));
    // Per-TV Undo cannot revert a shared profile transaction. Never create a
    // previous-policy undo snapshot for this projection.
    next_state.remove("_settings_undo");
    // Leave segment epoch/cache/undo target unchanged. The caller invokes
    // the canonical invalidation hook after commit under the held locks;
    // duplicating any such mutation here could increment twice or diverge.
    Ok(Staged { next, changed: true, segment_changed })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test-only normalizer; the production adapter must use the existing
    // segment/category normalization and legacy semantics, not this fixture.
    fn behavior() -> Value {
        json!({"controller_mode":"cooperative", "minimum_skip_length":"1",
            "segment_category_modes":"fixture-plan-A", "auto_play":"1", "skip_ads":"1",
            "skip_sponsorblock":"1", "auto_mute_mode":"normal", "early_audio_restore":"0"})
    }
    fn normalize(v: &Value) -> Option<Value> {
        // Confirm caller-supplied stale mirrors never reach the normalizer.
        if v.as_object()?.len() != BEHAVIOR_KEYS.len() || v.get("skip_categories").is_some()
            || v.get("mute_ads").is_some() { return None; }
        let mut v = v.clone();
        v["mute_ads"] = json!(if v["auto_mute_mode"] == "off" { "0" } else { "1" });
        v["skip_categories"] = json!(match v["segment_category_modes"].as_str()? {
            "fixture-plan-A" => "sponsor", "fixture-plan-B" => "intro", _ => return None,
        });
        Some(v)
    }
    fn state() -> Value {
        let mut policy = normalize(&behavior()).unwrap();
        policy["statistics"] = json!("1");
        policy["automation_schedule"] = json!("local-only-schedule");
        policy["whitelist"] = json!("local-only-whitelist");
        json!({"connection":"connected", "mute_known":true, "muted":false,
            "_settings_audio_busy":false, "command_pending":false, "auto_seek_pending":false,
            "ad_skip_pending":false, "ad_active":false, "policy_overrides":policy,
            "_settings_revision":5, "_segment_policy_epoch":7,
            "_settings_undo":{"previous":"existing"}, "undo_segment_available":true,
            "_undo_segment_target":{"target":"fixture"}, "name":"local TV", "id":"paired-fixture",
            "lifetime_stats":{"ad_mutes":4}, "period_stats":{"today":2}, "snooze":{"until":"fixture"}})
    }
    fn project(prior: &Value, behavior: &Value, statistics: bool, revision: u64) -> Result<Staged, ProjectionError> {
        stage_projection(prior, Some(Desired { behavior, statistics, expected_settings_revision: revision }), &normalize)
    }

    #[test]
    fn changed_profile_projects_only_behavior_and_independent_consent() {
        let old = state();
        let mut input = behavior();
        input["auto_mute_mode"] = json!("off");
        input["mute_ads"] = json!("1"); // stale legacy mirror is not trusted
        input["segment_category_modes"] = json!("fixture-plan-B");
        input["skip_categories"] = json!("incorrect-stale-categories");
        let out = project(&old, &input, false, 5).unwrap();
        assert!(out.changed && out.segment_changed);
        assert_eq!(out.next["policy_overrides"]["mute_ads"], "0");
        assert_eq!(out.next["policy_overrides"]["skip_categories"], "intro");
        assert_eq!(out.next["policy_overrides"]["statistics"], "0");
        for key in ["automation_schedule", "whitelist"] {
            assert_eq!(out.next["policy_overrides"][key], old["policy_overrides"][key]);
        }
        for key in ["name", "id", "lifetime_stats", "period_stats", "snooze", "connection", "mute_known", "muted"] {
            assert_eq!(out.next[key], old[key], "{key}");
        }
        assert_eq!(out.next["_settings_revision"], 6);
        // Stage leaves the segment epoch/cache/target untouched. The
        // canonical caller hook owns all invalidation after commit.
        for key in ["_segment_policy_epoch", "_undo_segment_target", "undo_segment_available"] {
            assert_eq!(out.next[key], old[key], "{key}");
        }
        assert!(out.next.get("_settings_undo").is_none());
        assert_eq!(old, state()); // staging has not mutated prior
    }

    #[test]
    fn consent_without_behavior_change_preserves_segment_epoch_and_history() {
        let old = state();
        let out = project(&old, &behavior(), false, 5).unwrap();
        assert!(out.changed && !out.segment_changed);
        assert_eq!(out.next["_settings_revision"], 6);
        assert_eq!(out.next["_segment_policy_epoch"], 7);
        assert_eq!(out.next["_undo_segment_target"], old["_undo_segment_target"]);
        assert_eq!(out.next["lifetime_stats"], old["lifetime_stats"]);
        assert!(out.next.get("_settings_undo").is_none());
    }

    #[test]
    fn consent_only_works_while_audio_owned_without_segment_or_playback_change() {
        let mut old=state();
        old["_settings_audio_busy"]=json!(true);
        old["ad_active"]=json!(true);
        old["muted"]=json!(true);
        let out=project(&old,&behavior(),false,5).unwrap();
        assert!(out.changed&&!out.segment_changed);
        assert_eq!(out.next["_settings_revision"],6);
        assert!(out.next.get("_settings_undo").is_none());
        assert_eq!(out.next["policy_overrides"]["statistics"],"0");
        for key in ["_settings_audio_busy","ad_active","muted","_segment_policy_epoch","_undo_segment_target","undo_segment_available"] {
            assert_eq!(out.next[key],old[key]);
        }
        let mut next=behavior();
        next["auto_mute_mode"]=json!("off");
        assert_eq!(project(&old,&next,false,5),Err(ProjectionError::Busy));
    }

    #[test]
    fn unchanged_or_unaffected_custom_leaves_everything_untouched_even_when_busy() {
        let mut old = state();
        old["ad_active"] = json!(true);
        let same = project(&old, &behavior(), true, 5).unwrap();
        assert_eq!(same, unchanged(&old));
        let unrelated = stage_projection(&old, None, &|_| -> Option<Value> { panic!("unaffected TV must not normalize") }).unwrap();
        assert_eq!(unrelated, unchanged(&old));
        assert_eq!(old["_settings_undo"]["previous"], "existing");
    }

    #[test]
    fn all_audio_busy_states_block_actual_projection() {
        let mut input = behavior(); input["auto_play"] = json!("0");
        for key in ["command_pending", "auto_seek_pending", "ad_skip_pending", "ad_active", "_settings_audio_busy", "muted"] {
            let mut s = state(); s[key] = json!(true);
            let before = s.clone();
            assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy), "{key}");
            assert_eq!(s, before);
        }
        let mut s = state(); s["mute_known"] = json!(false);
        assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy));
        s = state(); s.as_object_mut().unwrap().remove("_settings_audio_busy");
        assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy));
        s = state(); s["muted"] = Value::Null;
        assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy));
        s = state(); s["connection"] = json!("unexpected");
        assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy));
    }

    #[test]
    fn disconnected_unknown_audio_is_safe_only_without_reported_mute_or_private_ownership() {
        let mut input = behavior(); input["auto_play"] = json!("0");
        let mut s = state(); s["connection"] = json!("disconnected");
        s["mute_known"] = json!(false); s["muted"] = Value::Null;
        assert!(project(&s, &input, true, 5).unwrap().changed);
        s["_settings_audio_busy"] = json!(true);
        assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy));
        s["_settings_audio_busy"] = json!(false); s["muted"] = json!(true);
        assert_eq!(project(&s, &input, true, 5), Err(ProjectionError::Busy));
    }

    #[test]
    fn invalid_inputs_and_overflow_fail_before_any_visible_mutation() {
        let old = state();
        let mut input = behavior(); input["auto_play"] = json!("0");
        assert_eq!(project(&old, &input, true, 4), Err(ProjectionError::Conflict));
        let mut bad = input.clone(); bad["statistics"] = json!("0");
        assert_eq!(project(&old, &bad, true, 5), Err(ProjectionError::InvalidPolicy));
        bad = input.clone(); bad.as_object_mut().unwrap().remove("auto_play");
        assert_eq!(project(&old, &bad, true, 5), Err(ProjectionError::InvalidPolicy));
        bad = input.clone(); bad["segment_category_modes"] = json!("invalid");
        assert_eq!(project(&old, &bad, true, 5), Err(ProjectionError::InvalidPolicy));
        let corrupt = |v: &Value| { let mut v = normalize(v)?; v["identity"] = json!("unexpected"); Some(v) };
        assert_eq!(stage_projection(&old, Some(Desired {behavior:&input,statistics:true,expected_settings_revision:5}),&corrupt), Err(ProjectionError::InvalidPolicy));
        let mut exhausted = old.clone(); exhausted["_settings_revision"] = json!(u64::MAX);
        assert_eq!(project(&exhausted, &input, true, u64::MAX), Err(ProjectionError::RevisionExhausted));
        exhausted = old.clone(); exhausted["_segment_policy_epoch"] = json!(u64::MAX);
        // A non-segment policy change does not need segment epoch capacity.
        let non_segment = project(&exhausted, &input, true, 5).unwrap();
        assert!(non_segment.changed && !non_segment.segment_changed);
        assert_eq!(non_segment.next["_segment_policy_epoch"], u64::MAX);
        input["segment_category_modes"] = json!("fixture-plan-B");
        assert_eq!(project(&exhausted, &input, true, 5), Err(ProjectionError::RevisionExhausted));
        exhausted["_segment_policy_epoch"] = json!(u64::MAX - 1);
        let last_possible = project(&exhausted, &input, true, 5).unwrap();
        assert!(last_possible.segment_changed);
        // Exactly one more increment is available to the real hook.
        assert_eq!(last_possible.next["_segment_policy_epoch"], u64::MAX - 1);
        assert_eq!(old, state());
    }

    #[test]
    fn failed_fanout_staging_does_not_commit_first_tv() {
        let mut input = behavior(); input["auto_play"] = json!("0");
        let a = state(); let mut b = state(); b["ad_active"] = json!(true);
        let before = (a.clone(), b.clone());
        let staged: Result<Vec<_>, _> = [&a, &b].into_iter().map(|s| project(s, &input, true, 5)).collect();
        assert_eq!(staged, Err(ProjectionError::Busy));
        assert_eq!((a, b), before);
        // Integrator must never persist/publish the first stage until *all*
        // devices have succeeded; this pure helper cannot commit anything.
    }
}
