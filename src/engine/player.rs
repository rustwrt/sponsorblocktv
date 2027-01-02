use super::*;
use std::sync::atomic::{AtomicBool,Ordering};
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| text(v).parse().ok())
        .filter(|n| n.is_finite())
}
fn flag(v: &Value) -> Option<bool> {
    match v.as_bool() {
        Some(b) => Some(b),
        None => match v.to_string().trim_matches('"') {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
    }
}
// Only a well-formed receiver event can confirm a live screen. An HTTP
// response, roster, unknown event or empty playback notification is not
// receiver liveness evidence. Idle (no video) is valid when state is present.
fn receiver_evidence(name: &str, d: &Value) -> bool {
    if !d.is_object() {
        return false;
    }
    let state = |key: &str| num(&d[key]).is_some_and(|n|
        n.fract() == 0. && ((-2. ..=5.).contains(&n) || (1080. ..=1085.).contains(&n)));
    let position = |key: &str| num(&d[key]).is_some_and(|n| n >= 0.);
    let ad = || state("adState")
        || video(text(&d["adVideoId"])) || video(text(&d["videoId"]))
        || position("adCurrentTime") || position("adDuration")
        || position("currentTime") || position("duration")
        || flag(&d["isSkipEnabled"]).is_some() || flag(&d["isSkippable"]).is_some();
    match name {
        "nowPlaying" | "onStateChange" => state("state") || state("adState")
            || video(text(&d["videoId"])) || position("currentTime"),
        "adPlaying" | "onAdStateChange" => state("state") || ad(),
        "onVolumeChanged" => flag(&d["muted"]).is_some()
            || num(&d["volume"]).is_some_and(|n| (0. ..=100.).contains(&n)),
        _ => false,
    }
}

// Valid auxiliary data may update existing state without serving as a
// heartbeat. Completely malformed known events must not reach apply/confirm.
fn valid_receiver_event(name: &str, d: &Value) -> bool {
    if !matches!(name, "nowPlaying" | "onStateChange" | "adPlaying" |
        "onAdStateChange" | "onVolumeChanged") {
        return true;
    }
    if !d.is_object() {
        return false;
    }
    if receiver_evidence(name, d) {
        return true;
    }
    let position = |key: &str| num(&d[key]).is_some_and(|n| n >= 0.);
    match name {
        "nowPlaying" | "onStateChange" => {
            let queue = queue_list(&d["videoIds"]);
            d["videoId"].as_str().is_some_and(|v| v.is_empty() || video(v))
                || position("duration") || position("seekableStartTime") || position("seekableEndTime")
                || flag(&d["hasNext"]).is_some() || flag(&d["hasPrevious"]).is_some()
                || queue.is_some()
        }
        "adPlaying" | "onAdStateChange" => d["adId"].as_str().is_some_and(|id|
            !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)),
        _ => false,
    }
}

/// Auto Mute mode from policy: explicit enum wins, legacy mute_ads
/// boolean maps 1 -> normal, 0 -> off (downgrade-safe compat).
pub fn auto_mute_mode(policy: &Value) -> &'static str {
    match policy["auto_mute_mode"].as_str() {
        Some("off") => "off",
        Some("aggressive") => "aggressive",
        Some("normal") => "normal",
        _ if policy["mute_ads"] == "1" => "normal",
        _ => "off",
    }
}
fn video(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
// Immutable Core-side membership, parsed once at worker construction.
// Compact fixed-width IDs keep comparisons case-sensitive and allocation-free
// on the playback path. Legacy backend config has {id,name} rows; the
// portable effective snapshot can carry the canonical ID-only array.
#[derive(Default)]
struct VideoWhitelist {
    ids: Vec<[u8; 11]>,
}
impl VideoWhitelist {
    const MAX: usize = 1024;
    fn from_config(cfg: &Value) -> Result<Self> {
        let Some(value)=cfg.get("video_whitelist") else{return Ok(Self::default());};
        let id_only=value.as_array().and_then(|a|a.first()).is_some_and(Value::is_string);
        Self::parse(value,id_only,false)
    }
    fn from_wire(value:&Value)->Result<Self>{Self::parse(value,true,true)}
    fn parse(value:&Value,id_only:bool,canonical:bool)->Result<Self>{
        let list=value.as_array().filter(|a|a.len()<=Self::MAX).ok_or("invalid video whitelist")?;
        let mut ids=Vec::with_capacity(list.len());
        for row in list {
            let id=if id_only {row.as_str()} else {
                // The display name belongs to the backend/UI. Core needs
                // only ID and never uses a name to identify a video.
                row.as_object().and_then(|m|m.get("id")).and_then(Value::as_str)
            }.filter(|id|video(id)).ok_or("invalid video whitelist ID")?;
            let bytes: [u8;11]=id.as_bytes().try_into().map_err(|_|"invalid video whitelist ID")?;
            ids.push(bytes);
        }
        if !canonical{ids.sort_unstable();}
        if ids.windows(2).any(|w|w[0]>=w[1]){return Err("unsorted or duplicate video whitelist ID".into());}
        Ok(Self{ids})
    }
    fn is_empty(&self)->bool {self.ids.is_empty()}
    fn contains(&self,id:&str)->bool {
        let Ok(bytes)=<&[u8;11]>::try_from(id.as_bytes()) else{return false;};
        self.ids.binary_search(bytes).is_ok()
    }
}
const RUNTIME_CHANNEL_WHITELIST:&str="_runtime_channel_whitelist";
const RUNTIME_VIDEO_WHITELIST:&str="_runtime_video_whitelist";
const RUNTIME_SEEK_BUSY:&str="_runtime_segment_seek_busy";
// The backend publishes paired canonical arrays and bumps the segment
// policy epoch under the same worker state mutex. Cache only on startup or
// a new epoch; metadata workers capture the immutable channel list alongside
// their existing lookup generation. No RPC or file load on player ticks.
struct WhitelistCache {
    epoch:u64,
    managed:bool,
    valid:bool,
    videos:VideoWhitelist,
    channels:Arc<Vec<Value>>,
}
impl WhitelistCache {
    fn channel_wire(v:&Value)->Result<Arc<Vec<Value>>>{
        let rows=v.as_array().filter(|v|v.len()<=VideoWhitelist::MAX).ok_or("invalid runtime channel whitelist")?;
        let mut previous:Option<&str>=None;
        for row in rows{
            let id=row.as_str().filter(|id|id.len()==24&&id.starts_with("UC")&&id.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b))).ok_or("invalid runtime channel whitelist ID")?;
            if previous.is_some_and(|old|old>=id){return Err("unsorted or duplicate runtime channel whitelist".into());}
            previous=Some(id);
        }
        Ok(Arc::new(rows.clone()))
    }
    fn new(cfg:&Value,s:&Value)->Result<Self>{
        let mut cache=Self{epoch:s["_segment_policy_epoch"].as_u64().unwrap_or(0),managed:false,valid:true,
            videos:VideoWhitelist::from_config(cfg)?,channels:Arc::new(cfg["channel_whitelist"].as_array().cloned().unwrap_or_default())};
        if s.get(RUNTIME_CHANNEL_WHITELIST).is_some()||s.get(RUNTIME_VIDEO_WHITELIST).is_some(){cache.read_wire(s)?;}
        Ok(cache)
    }
    fn read_wire(&mut self,s:&Value)->Result<()>{
        // Never silently fall back to an old legacy list if a managed
        // snapshot is incomplete or malformed. Validate both before replacing.
        self.managed=true;
        let videos=VideoWhitelist::from_wire(&s[RUNTIME_VIDEO_WHITELIST])?;
        let channels=Self::channel_wire(&s[RUNTIME_CHANNEL_WHITELIST])?;
        self.videos=videos;self.channels=channels;self.valid=true;Ok(())
    }
    fn refresh(&mut self,s:&Value){
        let epoch=s["_segment_policy_epoch"].as_u64().unwrap_or(0);
        if self.epoch==epoch{return;}
        self.epoch=epoch;
        if self.managed||s.get(RUNTIME_CHANNEL_WHITELIST).is_some()||s.get(RUNTIME_VIDEO_WHITELIST).is_some(){
            if self.read_wire(s).is_err(){self.valid=false;}
        }
    }
}
// Standalone validation shares the exact runtime video parser; legacy
// channel rows are projected into the canonical channel parser.
pub(super) fn validate_standalone_whitelist(cfg:&Value)->Result<()>{
    VideoWhitelist::from_config(cfg)?;
    if let Some(raw)=cfg.get("channel_whitelist"){
        let rows=raw.as_array().filter(|v|v.len()<=VideoWhitelist::MAX).ok_or("invalid channel whitelist")?;
        let mut ids=Vec::with_capacity(rows.len());
        for row in rows{ids.push(row["id"].as_str().ok_or("invalid channel whitelist ID")?);}
        ids.sort_unstable();
        WhitelistCache::channel_wire(&json!(ids))?;
    }
    Ok(())
}
// One bounded parser for incoming frames and cached queue snapshots.
// Keep repeated IDs for display; individual mutations require unambiguous
// targets, and confirmation compares the actual current frame.
fn queue_list(v: &Value) -> Option<Vec<&str>> {
    let list: Vec<&str> = if let Some(raw) = v.as_str() {
        raw.split(',').take(201).collect()
    } else if let Some(rows) = v.as_array().filter(|q|q.len()<=200) {
        rows.iter().map(text).collect()
    } else { return None; };
    (list.len()<=200 && list.iter().all(|id|video(id))).then_some(list)
}
fn cached_queue(s: &Value) -> Option<Vec<&str>> {
    if s["queue_complete"] != true { return None; }
    queue_list(&s["queue"])
}
pub fn command(s: &Value, r: &Value) -> Result<(String, Value)> {
    let op = text(&r["action"]);
    let n = r["value"].as_i64().unwrap_or(i64::MIN);
    let t = text(&r["text"]);
    if matches!(op, "seek" | "skip_segment") && n < 0 {
        return Err("argument".into());
    }
    if s["ad_active"] == true && !matches!(op, "mute" | "volume" | "skip_ad") {
        return Err("ad active".into());
    }
    let (cmd, args) = match op {
        "play" | "pause" => (op, json!({})),
        "next" | "previous" if s[format!("has_{op}")] == true => (op, json!({})),
        "volume" if (0..=100).contains(&n) => ("setVolume", json!({"volume":n})),
        "mute"
            if (0..=1).contains(&n)
                && s["mute_known"] == true
                && num(&s["volume"]).unwrap_or(-1.) >= 0. =>
        {
            ("setVolume", json!({"muted":n==1,"volume":s["volume"]}))
        }
        "dpad" if matches!(t, "LEFT" | "RIGHT" | "ENTER" | "UP" | "DOWN" | "BACK") => {
            ("dpadCommand", json!({"key":t}))
        }
        "skip_ad" if s["ad_can_skip"] == true && s["ad_skip_pending"] != true => {
            ("skipAd", json!({}))
        }
        "play_video" | "queue_add" | "queue_next" | "queue_remove" if video(t) => {
            if op == "queue_remove" && (s["video_id"] == t ||
                cached_queue(s).is_none_or(|q|q.iter().filter(|id|**id==t).count()!=1)) {
                return Err("queue".into());
            }
            if op == "queue_next" && cached_queue(s).is_some_and(|q|
                q.iter().filter(|id|Some(**id)==s["video_id"].as_str()).count()!=1) {
                return Err("queue index".into());
            }
            (
                match op {
                    "play_video" => "setPlaylist",
                    "queue_add" => "addVideo",
                    "queue_next" => "insertVideo",
                    _ => "removeVideo",
                },
                json!({"videoId":t}),
            )
        }
        "queue_move"
            if video(t)
                && matches!(n, -1 | 1)
                && s["queue_complete"] == true
                && s["position_known"] == true =>
        {
            let mut q = s["queue"].as_array().ok_or("queue")?.clone();
            if cached_queue(s).is_none_or(|q|q.iter().filter(|id|Some(**id)==s["video_id"].as_str()).count()!=1) {
                return Err("queue index".into());
            }
            let cur = q
                .iter()
                .position(|x| x == &s["video_id"])
                .ok_or("current video")?;
            let i = q.iter().position(|x| x == t).ok_or("entry")?;
            let j = (i as i64 + n) as usize;
            if i <= cur || j <= cur || j >= q.len() || q.iter().filter(|x| *x == t).count() != 1 {
                return Err("queue index".into());
            }
            q.swap(i, j);
            (
                "setPlaylist",
                json!({"videoId":s["video_id"],"currentTime":s["position"],"currentIndex":cur,"videoIds":q.iter().map(text).collect::<Vec<_>>().join(",")}),
            )
        }
        "undo_segment" if s["undo_segment_available"]==true && s["position_known"]==true && s["ad_active"]==false => {
            let dest=num(&s["_undo_segment_target"]).ok_or("undo target")?;
            let lower=num(&s["seek_start"]).unwrap_or(0.);
            let upper=num(&s["seek_end"]).ok_or("duration")?;
            if !dest.is_finite()||dest<lower||dest>upper||upper<=lower{return Err("undo bounds".into())}
            ("seekTo",json!({"newTime":dest}))
        }
        "back10" | "forward10" | "seek" | "skip_segment" if s["position_known"] == true => {
            let pos = num(&s["position"]).ok_or("position")?;
            let end = num(&s["seek_end"]).ok_or("duration")?;
            let lower = num(&s["seek_start"]).unwrap_or(0.);
            if end <= lower {
                return Err("seek bounds".into());
            }
            let dest = match op {
                "back10" => pos - 10.,
                "forward10" => pos + 10.,
                "skip_segment" => {
                    let seg = &s["segments"][n as usize];
                    if num(&seg["start"]).ok_or("segment")? > pos + 1.
                        || num(&seg["end"]).ok_or("segment")? <= pos
                    {
                        return Err("segment".into());
                    }
                    num(&seg["end"]).unwrap()
                }
                _ => n as f64,
            };
            ("seekTo", json!({"newTime":dest.clamp(lower,end)}))
        }
        _ => return Err("command unavailable".into()),
    };
    Ok((cmd.into(), args))
}
// HTTP 404/no matching video is empty; malformed response is a failed
// lookup, not a successful empty segment set.
fn segment_items<'a>(data:&'a Value,id:&str)->Result<Option<&'a Vec<Value>>>{
    let rows=data.as_array().ok_or("invalid segment response")?;
    match rows.iter().find(|x|x["videoID"]==id){
        Some(row)=>Ok(Some(row["segments"].as_array().ok_or("invalid segment response")?)),
        None=>Ok(None)
    }
}
fn segments(api_url: &str, id: &str, cats: &str, plan:&segment_modes::Plan, minimum: f64) -> Result<Vec<segment_modes::SourceRow>> {
    let base = api_url.trim_end_matches('/');
    let hash = openssl::sha::sha256(id.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let prefix = if base == "https://sponsor.ajay.app/api" {
        5
    } else {
        4
    };
    let categories = cats
        .split(',')
        .map(|s| format!("category={}", net::encode(s)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!(
        "{base}/skipSegments/{}?{categories}&service=youtube&actionType=skip",
        &hash[..prefix]
    );
    let data = match net::json(&url, None) {
        Err(e) if e.to_string() == "HTTP 404" => return Ok(Vec::new()),
        v => v?,
    };
    let items=segment_items(&data,id)?.map(|v|v.as_slice()).unwrap_or(&[]);
    if !segment_modes::valid_minimum(minimum){return Err("invalid segment minimum".into())}
    Ok(segment_modes::source_rows(plan,items))
}
// A required whitelist lookup is a safety gate: unknown must not
// authorize a skip, but it must not permanently cache an empty result.
fn channel_gate(data: Value, status: &'static str, whitelist: &[Value], channel: &str)
    -> (Value, &'static str) {
    if !data.is_array() || status=="failed" || channel.is_empty() {
        return (Value::Null,"failed");
    }
    if whitelist.iter().any(|c|c.as_str()==Some(channel)||c["id"]==channel) {
        (json!([]),"disabled")
    } else { (data,status) }
}
/// Explicit pending restore of a mute this core owns, separate from
/// the mute-dispatch throttle. First send is immediate once policy
/// eligibility is confirmed by actual content evidence; retries are
/// bounded and each requires a fresh volume sample still showing
/// muted, so a lost acknowledgement never becomes force-unmute spam
/// and a timeout alone never restores.
struct Restore {
    /// Confirmed main-content evidence time (or policy hand-back time
    /// for mode off); restore latency is measured from here to ack.
    since: Instant,
    attempts: u8,
    last_sent: Option<Instant>,
    volume_seq_at_send: u64,
    volume: i64,
    shared_wait: Option<SharedRestoreWait>,
}
// Preserve only an existing dispatched restore when mere roster presence
// interrupts it. Re-admission needs new sole-reader evidence.
struct SharedRestoreWait{
    video:String,since:Instant,departed:bool,playing_confirmed:Option<Instant>,matching_volume:bool,
}
const RESTORE_MAX_ATTEMPTS: u8 = 4;
fn restore_retry_delay(attempts: u8) -> Duration {
    match attempts {
        0 | 1 => Duration::from_millis(550),
        2 => Duration::from_millis(1100),
        _ => Duration::from_millis(2200),
    }
}
// Required segment result only; optional title metadata has its own lane.
enum LookupReply {
    Segments(u64,String,Value,&'static str,Option<u64>),
    Source(u64,String,Vec<segment_modes::SourceRow>,f64,Option<u64>),
}
struct Ad {
    id: String,
    attempts: u16,
    at: Instant,
    // Immutable ad-epoch start. Position frames refresh only
    // sample_at; they must not postpone missing-ad-end detection.
    epoch_started: Instant,
    sample_at: Instant,
    skip_sent_at: Option<Instant>,
    skip_measure_at: Option<Instant>,
    main_video_id: String,
    // Receiver-reported ad content identity; display corroboration only.
    content_hint: Option<String>,
    // Independent early-identity qualification; never ad-end evidence.
    early_positive_at: Option<Instant>,
    early_hint_at: Option<Instant>,
    block_reason: &'static str,
    pos: f64,
    duration: f64,
    manual: bool,
    mute_counted: bool,
    mute_ad_observed: bool,
    // For the navigation-only exception require a recent positive ad
    // state, not generic receiver liveness or an identity-only event.
    positive_ad_at: Option<Instant>,
}
// Receiver display metadata is not identity or proof of a connection.
// Inspect only the current authenticated roster's single screen row.
// Never infer a friendly name from an opaque identifier. The reported
// brand/model fallback is explicitly sourced metadata, not an inferred name.
const RECEIVER_NAME_KEYS: [&str; 3] = ["name", "screenName", "deviceName"];

fn classify_receiver_name(row: &Value, key: &str, screen: &str, private_ids: &[&str])
    -> (Option<String>, &'static str)
{
    classify_name_component(row,key,screen,private_ids,false,100)
}

fn classify_name_component(row: &Value, key: &str, screen: &str, private_ids: &[&str],
                           model: bool, max_chars: usize)
    -> (Option<String>, &'static str)
{
    let Some(raw) = row[key].as_str() else {
        return (None, if row[key].is_null() { "absent" } else { "rejected" });
    };
    if raw.len() > 400 { return (None, "rejected"); }
    let name = raw.trim();
    if name.is_empty() { return (None, "absent"); }
    let lower = name.to_ascii_lowercase();
    let opaque = name.len() >= 24 && name.bytes().all(|b|
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'+' | b'/'));
    // A model field may legitimately contain long underscore-separated
    // hardware descriptors. Still reject an unbroken opaque token, or
    // a long opaque segment inside an otherwise model-shaped value.
    let model_shape = model && name.contains('_') &&
        name.split('_').all(|part| !part.is_empty() && part.len() < 24 &&
            part.bytes().all(|b|b.is_ascii_alphanumeric() || b == b'-'));
    if name.chars().count() > max_chars || (opaque && !model_shape)
        || raw.chars().any(|c| c.is_control() || matches!(c,
            '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' |
            '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'))
        || name.chars().any(|c| matches!(c, '/' | '\\' | '<' | '>' | '=' | '?' | '@'))
        || lower.starts_with("www.") || lower.starts_with("http:")
        || lower.starts_with("https:") || lower.starts_with("bearer ")
        || lower.starts_with("token:") || lower.starts_with("token ")
        || !name.chars().any(char::is_alphabetic)
        || std::iter::once(screen).chain(private_ids.iter().copied())
            .any(|id| !id.is_empty() && (name == id || (id.len() >= 8 && name.contains(id))))
        || ["id", "screenId", "screen_id", "loungeToken", "loungeIdToken", "authToken"]
            .iter().filter_map(|k|row[*k].as_str()).any(|id|
                !id.is_empty() && (name == id || (id.len() >= 8 && name.contains(id))))
    {
        return (None, "rejected");
    }
    if name.eq_ignore_ascii_case("YouTube on TV") || name.eq_ignore_ascii_case("YouTube") {
        return (None, "generic");
    }
    (Some(name.to_owned()), "distinct")
}

// Exact known fields only. Distinct values must agree, generic
// placeholders never override a real display name, and an invalid
// supplied field or conflict fails closed. Diagnostics contain enums only.
pub(super) fn receiver_name_fields(row: &Value, screen: &str, private_ids: &[&str])
    -> (Option<String>, &'static str, Value)
{
    let mut selected: Option<String> = None;
    let mut fields = json!({});
    let mut generic = false;
    let mut rejected = false;
    let mut conflict = false;
    for key in RECEIVER_NAME_KEYS {
        let (name, status) = classify_receiver_name(row, key, screen, private_ids);
        fields[key] = json!(status);
        generic |= status == "generic";
        rejected |= status == "rejected";
        if let Some(name) = name {
            if let Some(previous) = selected.as_ref() {
                conflict |= previous != &name;
            } else {
                selected = Some(name);
            }
        }
    }
    if conflict {
        for key in RECEIVER_NAME_KEYS {
            if fields[key] == "distinct" { fields[key] = json!("conflict"); }
        }
        return (None, "ambiguous", fields);
    }
    if rejected { return (None, "rejected", fields); }
    if selected.is_some() { return (selected, "available", fields); }
    (None, if generic { "generic" } else { "absent" }, fields)
}

// Never expose arbitrary nested state in either public snapshot.
pub(super) fn public_name_fields(fields: &Value) -> Value {
    if !fields.is_object() { return Value::Null; }
    let mut out = json!({});
    for k in RECEIVER_NAME_KEYS {
        let Some(status) = fields[k].as_str() else { return Value::Null; };
        if !matches!(status, "distinct" | "generic" | "absent" | "rejected" | "conflict") {
            return Value::Null;
        }
        out[k] = json!(status);
    }
    out
}

// Bound both encoded strings and already-decoded objects. The sink
// counts serialized bytes only, retaining and emitting no deviceInfo data.
struct MetadataBudget(usize);
impl std::io::Write for MetadataBudget {
    fn write(&mut self,b:&[u8])->std::io::Result<usize> {
        if b.len()>self.0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"metadata size"));
        }
        self.0-=b.len(); Ok(b.len())
    }
    fn flush(&mut self)->std::io::Result<()> { Ok(()) }
}

// For the actual Lounge JSON-string representation, reject duplicate
// known fields rather than silently taking the last one. Unknown fields
// are skipped without ever entering the retained metadata map.
fn parse_device_info(raw:&str)->Result<Value> {
    struct InfoVisitor;
    impl<'de> serde::de::Visitor<'de> for InfoVisitor {
        type Value=Value;
        fn expecting(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
            f.write_str("bounded device metadata object")
        }
        fn visit_map<M:serde::de::MapAccess<'de>>(self,mut map:M)->std::result::Result<Value,M::Error> {
            let mut known=serde_json::Map::new();
            let mut count=0;
            while let Some(k)=map.next_key::<String>()? {
                count+=1;
                if count>64 {return Err(serde::de::Error::custom("metadata fields"));}
                if matches!(k.as_str(),"brand"|"model"|"id"|"screenId"|"screen_id"|"loungeToken"|"loungeIdToken"|"authToken") {
                    if known.contains_key(&k) {return Err(serde::de::Error::custom("duplicate metadata"));}
                    known.insert(k,map.next_value::<Value>()?);
                } else {
                    let _:serde::de::IgnoredAny=map.next_value()?;
                }
            }
            Ok(Value::Object(known))
        }
    }
    let mut de=serde_json::Deserializer::from_str(raw);
    let value=serde::Deserializer::deserialize_map(&mut de,InfoVisitor)?;
    de.end()?;
    Ok(value)
}

fn device_info_name(row:&Value,screen:&str,private_ids:&[&str])
    -> (Option<String>, &'static str, Value)
{
    const LIMIT: usize = 8192;
    let parsed;
    let info = match row.get("deviceInfo") {
        None | Some(Value::Null) => return (None,"absent",Value::Null),
        Some(Value::String(raw)) => {
            if raw.len()>LIMIT { return (None,"rejected",Value::Null); }
            parsed=match parse_device_info(raw) {
                Ok(v)=>v, Err(_)=>return (None,"rejected",Value::Null)
            };
            &parsed
        }
        Some(v) => v,
    };
    if !info.is_object() || info.as_object().is_none_or(|o|o.len()>64)
        || serde_json::to_writer(MetadataBudget(LIMIT),info).is_err()
    { return (None,"rejected",Value::Null); }
    // If the nested metadata explicitly names a screen identity, it too
    // must agree. Do not treat a deviceInfo generic id as a screen id.
    if ["screenId","screen_id"].iter().any(|k|
        info.get(*k).is_some_and(|v|v.as_str()!=Some(screen)))
    { return (None,"rejected",Value::Null); }
    let mut known_ids=private_ids.to_vec();
    for k in ["id","screenId","screen_id","loungeToken","loungeIdToken","authToken"] {
        if let Some(id)=row[k].as_str() { known_ids.push(id); }
    }
    let component=|key,limit,model| {
        let (name,status)=classify_name_component(info,key,screen,&known_ids,model,limit);
        let placeholder=name.as_ref().is_some_and(|v|
            ["unknown","undefined","null","none","n/a","youtube","youtube on tv"]
                .iter().any(|p|v.eq_ignore_ascii_case(p)));
        if status=="generic" || placeholder { (None,"rejected") } else { (name,status) }
    };
    let (brand,brand_status)=component("brand",48,false);
    let (model,model_status)=component("model",100,true);
    let fields=json!({"brand":brand_status,"model":model_status});
    let (Some(brand),Some(model))=(brand,model) else {
        return (None,if brand_status=="rejected"||model_status=="rejected"{"rejected"}else{"absent"},fields);
    };
    let display=format!("{brand} {model}");
    if display.chars().count()>100 || display.len()>400 ||
        std::iter::once(screen).chain(known_ids.iter().copied()).any(|id|
            !id.is_empty() && (display==id || (id.len()>=8 && display.contains(id))))
    { return (None,"rejected",fields); }
    (Some(display),"available",fields)
}

pub(super) fn public_device_info_fields(fields:&Value)->Value {
    if !fields.is_object() { return Value::Null; }
    let mut out=json!({});
    for k in ["brand","model"] {
        let Some(status)=fields[k].as_str() else {return Value::Null;};
        if !matches!(status,"distinct"|"absent"|"rejected") {return Value::Null;}
        out[k]=json!(status);
    }
    out
}

type ReceiverName=Option<(String,&'static str)>;

// Last-known display metadata is separate from live receiver proof.
// It never participates in connection, mute, pairing, or handoff decisions.
const NAME_CACHE_MAX: u64 = 1024;
struct NameCacheRecord { schema:u32, device:String, name:String, source:String }
// The locked serde dependency has no derive feature. Use the existing
// deserializer directly, retaining strict duplicate/unknown/type checks.
impl<'de> serde::Deserialize<'de> for NameCacheRecord {
    fn deserialize<D:serde::Deserializer<'de>>(d:D)->std::result::Result<Self,D::Error>{
        struct RecordVisitor;
        impl<'de> serde::de::Visitor<'de> for RecordVisitor {
            type Value=NameCacheRecord;
            fn expecting(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
                f.write_str("a strict TV name cache record")
            }
            fn visit_map<M:serde::de::MapAccess<'de>>(self,mut map:M)->std::result::Result<Self::Value,M::Error>{
                use serde::de::Error as _;
                let (mut schema,mut device,mut name,mut source)=(None,None,None,None);
                while let Some(key)=map.next_key::<String>()? {
                    macro_rules! field {
                        ($slot:ident,$key:literal) => {{
                            if $slot.is_some(){return Err(M::Error::duplicate_field($key));}
                            $slot=Some(map.next_value()?);
                        }};
                    }
                    match key.as_str(){
                        "schema"=>field!(schema,"schema"),
                        "device"=>field!(device,"device"),
                        "name"=>field!(name,"name"),
                        "source"=>field!(source,"source"),
                        _=>return Err(M::Error::unknown_field(&key,&["schema","device","name","source"])),
                    }
                }
                Ok(NameCacheRecord{
                    schema:schema.ok_or_else(||M::Error::missing_field("schema"))?,
                    device:device.ok_or_else(||M::Error::missing_field("device"))?,
                    name:name.ok_or_else(||M::Error::missing_field("name"))?,
                    source:source.ok_or_else(||M::Error::missing_field("source"))?,
                })
            }
        }
        d.deserialize_map(RecordVisitor)
    }
}
pub(super) fn valid_last_receiver_name(name:&Value,source:&Value,screen:&str)->ReceiverName {
    let source=match source.as_str()? {
        "lounge_receiver"=>"lounge_receiver",
        "lounge_device_info"=>"lounge_device_info",
        _=>return None,
    };
    let row=json!({"name":name});
    let (validated,status)=classify_name_component(&row,"name",screen,&[],false,100);
    let n=validated?;
    if status!="distinct" || name.as_str()!=Some(n.as_str()) ||
        ["youtube tv","unknown","undefined","null","none","n/a"].iter().any(|p|n.eq_ignore_ascii_case(p)) {return None;}
    Some((n,source))
}
fn read_receiver_name_cache(path:&Path,screen:&str,device:&str)->Result<ReceiverName> {
    use std::os::unix::fs::MetadataExt;
    let f=match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(path) {
        Ok(f)=>f, Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None), Err(e)=>return Err(e.into()),
    };
    let m=f.metadata()?;
    if !m.is_file() || m.uid()!=unsafe{libc::geteuid()} || m.mode()&0o077!=0 || m.len()>NAME_CACHE_MAX {return Err("unsafe name cache".into());}
    let mut bytes=Vec::new(); f.take(NAME_CACHE_MAX+1).read_to_end(&mut bytes)?;
    if bytes.len() as u64>NAME_CACHE_MAX {return Err("oversized name cache".into());}
    let value:NameCacheRecord=serde_json::from_slice(&bytes)?;
    if value.schema!=1 || value.device!=device {return Err("name cache identity".into());}
    valid_last_receiver_name(&json!(value.name),&json!(value.source),screen).map(Some).ok_or_else(||"invalid name cache".into())
}


fn receiver_display_name(d: &Value, screen: &str, private_ids: &[&str])
    -> (ReceiverName, &'static str, Value, &'static str, Value)
{
    let parsed;
    let roster = if let Some(raw) = d["devices"].as_str() {
        if raw.len() > 64 * 1024 { return (None, "rejected", Value::Null, "unobserved", Value::Null); }
        parsed = serde_json::from_str::<Value>(raw).unwrap_or(Value::Null);
        parsed.as_array()
    } else {
        d["devices"].as_array()
    };
    let Some(roster) = roster else { return (None, "rejected", Value::Null, "unobserved", Value::Null); };
    if roster.len() > 128 || roster.iter().any(|r|
        r["type"].as_str().is_none_or(str::is_empty))
    {
        return (None, "rejected", Value::Null, "unobserved", Value::Null);
    }
    let mut screens = roster.iter().filter(|r| r["type"] == "LOUNGE_SCREEN");
    let Some(row) = screens.next() else { return (None, "absent", Value::Null, "unobserved", Value::Null); };
    if screens.next().is_some() { return (None, "ambiguous", Value::Null, "unobserved", Value::Null); }
    if screen.is_empty() || ["screenId", "screen_id"].iter().any(|k|
        row.get(*k).is_some_and(|v| v.as_str() != Some(screen)))
    {
        return (None, "identity_mismatch", Value::Null, "unobserved", Value::Null);
    }
    let (name,status,fields)=receiver_name_fields(row,screen,private_ids);
    if let Some(name)=name {
        return (Some((name,"lounge_receiver")),status,fields,"unobserved",Value::Null);
    }
    if !matches!(status,"absent"|"generic") {
        return (None,status,fields,"unobserved",Value::Null);
    }
    let (name,info_status,info_fields)=device_info_name(row,screen,private_ids);
    if let Some(name)=name {
        return (Some((name,"lounge_device_info")),"available",fields,info_status,info_fields);
    }
    (None,status,fields,info_status,info_fields)
}

// One exact autoplay or automatic seek POST owns this ticket. Dropping
// an unqueued ticket, canceled queued Post, or terminal writer job releases
// its reservation. Player keeps an independent observer across session reset.
pub(super) struct AutomaticWriteTicket(Arc<AtomicBool>);
impl Drop for AutomaticWriteTicket {
    fn drop(&mut self){self.0.store(false,Ordering::Release);}
}
pub struct Player {
    debug: rustwrt_cast_core::survey_diag::Handle,
    state: State,
    pub cfg: Arc<Value>,
    pub last: Instant,
    screen_present: bool,
    roster_seen: bool,
    receiver_name: ReceiverName,
    last_receiver_name: ReceiverName,
    saved_receiver_name: ReceiverName,
    name_cache: Option<(PathBuf,String)>,
    name_write_after: Instant,
    mute_sent: Option<Instant>,
    mute_sent_ad_started: Option<Instant>,
    unmute_sent: Option<Instant>,
    ad_started: Option<Instant>,
    stats_visible: Option<bool>,
    stats_day: Option<statistics::CalendarStamp>,
    stats_dirty: bool,
    stats_retry: Instant,
    stats_path: PathBuf,
    stats: Option<statistics::Store>,
    session: statistics::Counts,
    ad: Option<Ad>,
    owned: bool,
    // This ownership episode used the narrow TV-origin navigation ad
    // exception. Preserve across retries/reset while ownership survives.
    preroll_owned: bool,
    // Volume sample our mute was dispatched at; an unexpected change
    // while owned is external control, not ours to restore over.
    owned_volume: Option<i64>,
    // Statistics evidence is separate from recovery ownership.
    mute_credit_pending_at: Option<Instant>,
    mute_credit_confirmed: bool,
    mute_credit_at: Option<Instant>,
    // Manual/external audio intervention suppresses Auto Mute until the
    // next main-playing transition or an explicit mode change.
    audio_suppressed: bool,
    // An unrequested receiver unmute of our confirmed non-ad idle mute,
    // at the same volume, is respected throughout the menu. Aggressive
    // may re-arm only for a subsequently proven ad with matching fresh
    // audio and sole-controller evidence. Explicit controls and changes
    // of volume/roster invalidate this narrow exception.
    idle_unmute_rearm_volume: Option<i64>,
    was_main: bool,
    mode_seen: &'static str,
    aggressive_attempts: u8,
    volume_at: Option<Instant>,
    playback_at: Option<Instant>,
    // Actual content evidence, distinct from heartbeat/roster/ad
    // evidence: content_at = main state Playing/Paused outside an ad,
    // main_at = confirmed main Playing with a valid video id.
    content_at: Option<Instant>,
    main_at: Option<Instant>,
    // Opt-in early restore requires a recent complete receiver buffering sample.
    early_at: Option<Instant>,
    // Exact content identity retained only after existing explicit ad end.
    early_identity: Option<(String,Instant)>,
    restore: Option<Restore>,
    restore_attempts_total: u8,
    volume_seq: u64,
    last_mute_at: Option<Instant>,
    restore_until: Option<Instant>,
    // Only an admitted automatic mute with a matching full actual-TV
    // confirmation can qualify for the narrow reconnect grace. The
    // original recovery deadline is never moved, including on reset.
    recovery_mute_admitted: bool,
    recovery_mute_confirmed: bool,
    recovery_roster_exact: bool,
    recovery_volume_matching: bool,
    recovery_grace_used: bool,
    recovery_grace_until: Option<Instant>,
    mute_at: Option<Instant>,
    sample: Instant,
    pos: f64,
    // Local rate-boundary projection, never receiver freshness/position proof.
    speed_anchor: Option<(Instant,f64)>,
    speed_projection_invalid: bool,
    offset: f64,
    pending_video: String,
    // Optional playback-instance evidence, private to this receiver reader.
    playback_nonce: Option<(String,String)>,
    // Display-only last accepted loaded position and its own freshness.
    buffer_sample: Option<(Instant,f64)>,
    buffer_nonce_ready: bool,
    retired_playback_nonces: std::collections::VecDeque<String>,
    nav: Value,
    pending: Option<(Value, Value, Value, Instant)>,
    command_measure_valid: bool,
    manual_deadline: Option<Instant>,
    autoplay_active: Option<Arc<AtomicBool>>,
    autoplay_ticket: Option<AutomaticWriteTicket>,
    seek_write_active: Option<Arc<AtomicBool>>,
    seek_write_ticket: Option<AutomaticWriteTicket>,
    control_writes:super::control_writes::Writes,
    control_write_ticket:Option<super::control_writes::WriteTicket>,
    seek: Option<(f64, f64, Instant)>,
    seek_measure_at: Option<Instant>,
    undo: super::segment_undo::UndoWindow,
    journal:super::observability::Journal,
    selected_reason:Option<super::observability::Reason>,
    undo_policy_epoch:u64,
    lookup: Option<mpsc::Receiver<LookupReply>>,
    // Private confirmed duration and retained source from this lookup only.
    segment_duration:Option<f64>,
    segment_source:Option<(Vec<segment_modes::SourceRow>,f64,u64)>,
    title:super::title_metadata::Lane,
    lookup_generation:u64,
    lookup_request_generation:u64,
    lookup_diag_key:String,
    #[cfg(any(test, feature = "handoff-runtime"))]
    trial_metadata_group: Option<Arc<super::teardown_trial::TaskGroup>>,
    #[cfg(any(test, feature = "handoff-runtime"))]
    trial_metadata_task: Option<super::teardown_trial::Cancel>,
    #[cfg(any(test, feature = "handoff-runtime"))]
    trial_audio_unresolved: bool,
    #[cfg(any(test, feature = "handoff-runtime"))]
    trial_unmuted_serial: Option<u64>,
    lookup_key: String,
    retry: Instant,
    whitelists: WhitelistCache,
}
impl Player {
    pub fn new(state: State, path: PathBuf, cfg: impl Into<Arc<Value>>, offset: f64) -> Result<Self> {
        let cfg=cfg.into();
        // Fail closed on malformed configured IDs before running a worker;
        // no policy load or parsing occurs on the receiver event path.
        let whitelists={let s=state.lock().map_err(|_|"invalid whitelist state")?;WhitelistCache::new(&cfg,&s)?};
        let stats=statistics::Store::read(&path).map_err(|_|eprintln!("Unable to read statistics; preserving file")).ok();
        let now = Instant::now();
        let title=super::title_metadata::Lane::new();
        let journal=super::observability::Journal::default();
        if let Ok(mut s)=state.lock(){
            journal.publish(&mut s);
            // Fresh worker starts with no owned or queued audio action. Keep
            // any prior marker conservative rather than clearing it here.
            if s.get(settings::AUDIO_BUSY_KEY).is_none(){s[settings::AUDIO_BUSY_KEY]=json!(false);}
            if s.get(RUNTIME_SEEK_BUSY).is_none(){s[RUNTIME_SEEK_BUSY]=json!(false);}
            s[super::control_writes::WRITE_BUSY]=json!(false);
        }
        Ok(Self {
            debug: Default::default(),
            state,
            cfg,
            last: now,
            screen_present: false,
            roster_seen: false,
            receiver_name: None,
            last_receiver_name: None,
            saved_receiver_name: None,
            name_cache: None,
            name_write_after: now,
            mute_sent: None,
            mute_sent_ad_started: None,
            unmute_sent: None,
            ad_started: None,
            stats_visible: None,
            stats_day: None,
            stats_dirty: false,
            stats_retry: now,
            stats_path: path,
            stats,
            session: Default::default(),
            ad: None,
            owned: false,
            preroll_owned: false,
            owned_volume: None,
            mute_credit_pending_at: None,
            mute_credit_confirmed: false,
            mute_credit_at: None,
            audio_suppressed: false,
            idle_unmute_rearm_volume: None,
            was_main: false,
            mode_seen: "",
            aggressive_attempts: 0,
            volume_at: None,
            playback_at: None,
            content_at: None,
            main_at: None,
            early_at: None,
            early_identity: None,
            restore: None,
            restore_attempts_total: 0,
            volume_seq: 0,
            last_mute_at: None,
            restore_until: None,
            recovery_mute_admitted: false,
            recovery_mute_confirmed: false,
            recovery_roster_exact: false,
            recovery_volume_matching: false,
            recovery_grace_used: false,
            recovery_grace_until: None,
            mute_at: None,
            sample: now,
            pos: 0.,
            speed_anchor: None,
            speed_projection_invalid: false,
            offset,
            pending_video: String::new(),
            playback_nonce: None,
            buffer_sample: None,
            buffer_nonce_ready: false,
            retired_playback_nonces: Default::default(),
            nav: json!({}),
            pending: None,
            command_measure_valid: false,
            manual_deadline: None,
            autoplay_active: None,
            autoplay_ticket: None,
            seek_write_active: None,
            seek_write_ticket: None,
            control_writes:Default::default(),
            control_write_ticket:None,
            seek: None,
            seek_measure_at: None,
            undo: Default::default(),
            journal,
            selected_reason:None,
            undo_policy_epoch:0,
            lookup: None,
            segment_duration:None,segment_source:None,
            title,
            lookup_generation:0,
            lookup_request_generation:0,
            lookup_diag_key:String::new(),
            #[cfg(any(test, feature = "handoff-runtime"))] trial_metadata_group: None,
            #[cfg(any(test, feature = "handoff-runtime"))] trial_metadata_task: None,
            #[cfg(any(test, feature = "handoff-runtime"))] trial_audio_unresolved: false,
            #[cfg(any(test, feature = "handoff-runtime"))] trial_unmuted_serial: None,
            lookup_key: String::new(),
            retry: now,
            whitelists,
        })
    }
    #[cfg(any(test, feature = "handoff-runtime"))]
    pub(super) fn attach_trial_metadata(&mut self, group:Arc<super::teardown_trial::TaskGroup>) {
        self.trial_metadata_group=Some(group);
    }
    /// Trial-only internal evidence, read both BEFORE reset/drain can
    /// erase command flags and AFTER teardown. Does not infer safety
    /// from the public 'disconnected' value or mutate pending ownership.
    #[cfg(any(test, feature = "handoff-runtime"))]
    pub(super) fn handoff_trial_clean(&self) -> bool {
        if self.stats_dirty || self.title.busy() || self.debug.lock().map_or(true,|mut c|c.active()) {return false;}
        if self.trial_metadata_task.as_ref().is_some_and(|t|!t.joined()) {return false;}
        if self.trial_audio_unresolved {
            let proven=self.trial_unmuted_serial.is_some_and(|serial|
                self.trial_metadata_group.as_ref().is_some_and(|g|g.drained() && g.write_serial()==Some(serial)));
            if !proven {return false;}
        }
        let Ok(s) = self.state.lock() else { return false; };
        s["connection"] == "disconnected" && s["muted"] != true
            && s["command_pending"] == false && s["ad_active"] != true
            && s["ad_skip_pending"] != true && s["auto_seek_pending"] != true
            && !self.autoplay_pending() && !self.seek_write_pending() && !self.owned && self.owned_volume.is_none() && self.restore.is_none()
            && self.restore_until.is_none() && self.mute_sent.is_none()
            && self.unmute_sent.is_none() && self.mute_at.is_none()
            && self.ad.is_none() && self.ad_started.is_none()
            && self.pending.is_none() && self.pending_video.is_empty()
            && self.seek.is_none() && self.lookup.is_none()
            // The trial worker also forbids prior bind/session transports.
    }
    /// An online control session may be detached without a TV playback
    /// command only at a fresh, confirmed clean content boundary. Remote
    /// playback continues independently; the next image rebinds. Do not
    /// hand over an unresolved mute, seek, manual command or debug capture.
    #[cfg(any(test, feature = "handoff-runtime"))]
    pub(super) fn handoff_online_candidate(&self)->bool{
        if self.stats_dirty || self.title.busy() || self.audio_suppressed || self.audio_urgent() ||
            self.trial_metadata_task.as_ref().is_some_and(|t|!t.joined()) ||
            self.debug.lock().map_or(true,|mut c|c.active()){return false;}
        let Ok(s)=self.state.lock() else{return false;};
        s["connection"]=="connected" && matches!(s["playback"].as_i64(),Some(1|2)) &&
            s["muted"]!=true &&
            s["command_pending"]==false && s["ad_active"]!=true && s["ad_skip_pending"]!=true &&
            s["auto_seek_pending"]!=true &&
            !self.autoplay_pending() && !self.owned && self.owned_volume.is_none() && self.restore.is_none() &&
            self.restore_until.is_none() && self.mute_sent.is_none() && self.unmute_sent.is_none() &&
            self.mute_at.is_none() && self.ad.is_none() && self.ad_started.is_none() &&
            self.pending.is_none() && self.pending_video.is_empty() && self.manual_deadline.is_none_or(|t|Instant::now()>=t) &&
            self.seek.is_none() && self.lookup.is_none()
    }
    #[cfg(any(test, feature = "handoff-runtime"))]
    pub(super) fn handoff_online_clean(&self)->bool{
        if !self.handoff_online_candidate() ||
            self.content_at.is_none_or(|t|t.elapsed()>=Duration::from_secs(5)) ||
            self.volume_at.is_none_or(|t|t.elapsed()>=Duration::from_secs(5)){return false;}
        if self.trial_audio_unresolved && !self.trial_unmuted_serial.is_some_and(|serial|
            self.trial_metadata_group.as_ref().is_some_and(|g|g.write_serial()==Some(serial))){return false;}
        let Ok(s)=self.state.lock()else{return false;};
        s["mute_known"]==true && s["muted"]==false &&
            s["volume"].as_i64().is_some_and(|v|(0..=100).contains(&v))
    }
    pub fn playing(&self) -> bool {
        self.state.lock().unwrap()["playback"] == 1
    }
    pub fn connected(&self) -> bool {
        self.state.lock().unwrap()["connection"] == "connected"
    }
    pub(super) fn init_receiver_name_cache(&mut self,path:PathBuf,screen:&str,device:&str) {
        match read_receiver_name_cache(&path,screen,device) {
            Ok(name)=>{
                self.last_receiver_name=name.clone(); self.saved_receiver_name=name;
                self.name_cache=Some((path,device.to_owned()));
                let mut state=self.state.lock().unwrap(); Self::publish_last_receiver_name(&self.last_receiver_name,&mut state);
            }
            Err(_)=>eprintln!("Unable to read TV name cache; preserving file"),
        }
    }
    fn publish_last_receiver_name(name:&ReceiverName,s:&mut Value) {
        s["last_reported_name"]=json!(name.as_ref().map(|(n,_)|n));
        s["last_reported_name_source"]=json!(name.as_ref().map(|(_,source)|*source));
    }
    fn remember_receiver_name(&mut self,s:&mut Value) {
        // A generic, missing, malformed or ambiguous sample never replaces a verified name.
        if let Some((name,source))=&self.receiver_name {
            if let Some(known)=valid_last_receiver_name(&json!(name),&json!(source),"") {
                self.last_receiver_name=Some(known);
                Self::publish_last_receiver_name(&self.last_receiver_name,s);
            }
        }
    }
    fn flush_receiver_name(&mut self) {
        if self.last_receiver_name==self.saved_receiver_name || Instant::now()<self.name_write_after ||
            self.in_ad() || self.owned || self.mute_sent.is_some() || self.unmute_sent.is_some() || self.restore.is_some() {return;}
        let Some((path,device))=self.name_cache.as_ref() else{return;};
        let Some((name,source))=self.last_receiver_name.as_ref() else{return;};
        {let s=self.state.lock().unwrap(); if s["command_pending"]==true||s["ad_active"]==true||s["ad_skip_pending"]==true{return;}}
        // At most one write attempt per 30s, never for polling or repeated identical names.
        self.name_write_after=Instant::now()+Duration::from_secs(30);
        if save(path,&json!({"schema":1,"device":device,"name":name,"source":source})).is_ok(){
            self.saved_receiver_name=self.last_receiver_name.clone();
        }else{eprintln!("Unable to save TV name cache");}
    }
    // Called only by the authenticated Session, after its sequence check.
    pub(super) fn observe_receiver_name(&mut self, d: &Value, screen: &str, ids: &[&str]) {
        if let Ok(mut capture)=self.debug.lock(){capture.metadata(d,screen);}
        let (name, status, fields, info_status, info_fields) = receiver_display_name(d, screen, ids);
        self.receiver_name = name;
        let state=self.state.clone();
        let mut s = state.lock().unwrap();
        s["reported_name_status"] = json!(status);
        s["reported_name_fields"] = fields;
        s["reported_name_device_info_status"] = json!(info_status);
        s["reported_name_device_info_fields"] = info_fields;
        if s["connection"] == "connected" {
            Self::publish_receiver_name(&self.receiver_name, &mut s);
            self.remember_receiver_name(&mut s);
        } else {
            s["reported_name"] = Value::Null;
            s["reported_name_source"] = Value::Null;
        }
    }
    pub(super) fn observe_name_lookup_fields(&mut self, auth: &Value, availability: &Value) {
        let mut s = self.state.lock().unwrap();
        s["reported_name_auth_fields"] = public_name_fields(auth);
        s["reported_name_availability_fields"] = public_name_fields(availability);
    }
    fn publish_receiver_name(name: &ReceiverName, s: &mut Value) {
        s["reported_name"] = json!(name.as_ref().map(|(n,_)|n));
        s["reported_name_source"] = json!(name.as_ref().map(|(_,source)|*source));
    }
    fn clear_receiver_name(s: &mut Value) {
        Self::publish_receiver_name(&None, s);
        s["reported_name_status"] = json!("unobserved");
        s["reported_name_device_info_status"]=json!("unobserved");
        for k in ["reported_name_fields","reported_name_auth_fields","reported_name_availability_fields","reported_name_device_info_fields"] { s[k]=Value::Null; }
    }
    pub fn debug_handle(&self) -> rustwrt_cast_core::survey_diag::Handle {
        self.debug.clone()
    }
    pub(super) fn debug_phase(&self,event:&str,reason:Option<&str>,count:Option<u32>,wait:Option<u64>){
        if let Ok(mut c)=self.debug.lock(){c.phase(event,reason,count,wait);}
    }
    pub(super) fn debug_command(&self,event:&str,group:&str,action:Option<&str>,muted:Option<bool>,ok:Option<bool>){
        if let Ok(mut c)=self.debug.lock(){c.command(event,group,action,muted,ok);}
    }
    fn debug_manual(&self,action:Option<&str>,phase:&str,reason:Option<&str>,duration:Option<u64>){
        if let Some(action)=action.and_then(rustwrt_cast_core::survey_diag::manual_action){
            if let Ok(mut c)=self.debug.lock(){c.manual_control(action,phase,reason,duration);}
        }
    }
    pub(super) fn debug_snapshot(&self){
        if let Ok(mut c)=self.debug.lock(){if c.active(){if let Ok(state)=self.state.lock(){c.telemetry(&state);}}}
    }
    /// Receiver proof is independent of the diagnostic capture. A confirmed current receiver
    /// stream: valid receiver evidence, connected, screen in roster.
    pub fn debug_confirmed(&self, name: &str, v: &Value) -> bool {
        !self.reject_playback_nonce(name,v) && receiver_evidence(name, v) && self.connected() && !self.waiting_for_screen()
    }
    fn main_playing(&self, s: &Value) -> bool {
        self.ad.is_none() && s["playback"] == 1 && video(text(&s["video_id"]))
    }
    // The buffering report can precede a late ad notification. This is an
    // opt-in trade-off, not proof that no advertisement is forthcoming.
    fn early_main(&self, s: &Value) -> bool {
        matches!(auto_mute_mode(&s["policy_overrides"]), "normal" | "aggressive")
            && s["policy_overrides"]["early_audio_restore"] == "1"
            && self.ad.is_none() && s["playback"] == 3
            && video(text(&s["video_id"]))
            && self.early_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            && self.early_identity.as_ref().is_none_or(|(_,until)|Instant::now()<*until&&
                s["command_pending"]==false&&s["auto_seek_pending"]==false&&self.pending.is_none()&&
                self.pending_video.is_empty()&&self.seek.is_none()&&!self.seek_write_pending())
    }
    // Event and command traffic still uses the live Lounge channel.
    pub fn signal_timeout(&self, waiting: bool) -> u64 {
        if waiting && self.waiting_for_screen() {
            45
        } else if waiting {
            7
        } else {
            15
        }
    }
    pub fn waiting_for_screen(&self) -> bool {
        self.roster_seen && !self.screen_present
    }
    pub fn screen_here(&self) -> bool {
        self.screen_present
    }
    pub fn probe_period(&self) -> Duration {
        if self.in_ad() || (self.owned && self.restore.is_some()) {
            return Duration::from_secs(1);
        }
        let s = self.state.lock().unwrap();
        if s["connection"] != "connected" {
            return Duration::from_secs(if self.screen_present { 1 } else { 2 });
        }
        if s["playback"] == 3 || s["playback"] == -2 {
            return Duration::from_secs(1);
        }
        let stable = s["playback"] == 1
            && s["position_known"] == true
            && self.pending.is_none()
            && self.seek.is_none();
        if stable && self.pos < 15.0 {
            return Duration::from_secs(1);
        }
        Duration::from_secs(if stable { 2 } else { 6 })
    }
    pub fn in_ad(&self) -> bool {
        self.ad.is_some()
    }
    fn invalidate_mute_credit(&mut self) {
        self.mute_credit_pending_at = None;
        self.mute_credit_confirmed = false;
        self.mute_credit_at = None;
    }
    // Credit each actual ad covered by a confirmed owned mute; never
    // derive ad latency from a non-ad or prior-ad dispatch.
    fn credit_muted_ad(&mut self, s: &mut Value) {
        if !self.owned || !self.mute_credit_confirmed
            || self.mute_credit_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
            || self.audio_suppressed || self.unmute_sent.is_some() || self.restore.is_some()
            || s["mute_known"] != true || s["muted"] != true
            || num(&s["volume"]).map(|v| v as i64) != self.owned_volume
            || auto_mute_mode(&s["policy_overrides"]) == "off"
            || s["policy_overrides"]["controller_mode"] == "passive"
            || (s["policy_overrides"]["controller_mode"] == "cooperative"
                && num(&s["controller_count"]).unwrap_or(0.) > 1.)
        { return; }
        let Some(a) = self.ad.as_mut() else { return; };
        if a.manual || a.mute_counted || !a.mute_ad_observed { return; }
        a.mute_counted = true;
        s["ad_mute_reason"] = json!("confirmed");
        self.record(s, "ad_mutes", 0.);
    }
    fn autoplay_pending(&self)->bool{
        self.autoplay_active.as_ref().is_some_and(|token|token.load(Ordering::Acquire))
    }
    fn reserve_autoplay(&mut self,s:&mut Value){
        let active=Arc::new(AtomicBool::new(true));
        self.autoplay_active=Some(active.clone());
        self.autoplay_ticket=Some(AutomaticWriteTicket(active));
        self.publish_settings_audio_busy(s);
    }
    pub(super) fn take_autoplay_ticket(&mut self)->Option<AutomaticWriteTicket>{
        self.autoplay_ticket.take()
    }
    fn seek_write_pending(&self)->bool{
        self.seek_write_active.as_ref().is_some_and(|active|active.load(Ordering::Acquire))
    }
    fn reserve_seek_write(&mut self,s:&mut Value){
        self.clear_buffer(s);self.buffer_nonce_ready=false;
        let active=Arc::new(AtomicBool::new(true));
        self.seek_write_active=Some(active.clone());
        self.seek_write_ticket=Some(AutomaticWriteTicket(active));
        self.publish_seek_busy(s);
    }
    pub(super) fn take_seek_write_ticket(&mut self)->Option<AutomaticWriteTicket>{self.seek_write_ticket.take()}
    pub(super) fn take_control_write_ticket(&mut self)->Option<super::control_writes::WriteTicket>{self.control_write_ticket.take()}
    fn publish_seek_busy(&self,s:&mut Value){
        let write=self.seek_write_pending();
        if s[RUNTIME_SEEK_BUSY].as_bool()!=Some(write){s[RUNTIME_SEEK_BUSY]=json!(write);}
        let pending=write||self.seek.is_some();
        if s["auto_seek_pending"].as_bool()!=Some(pending){s["auto_seek_pending"]=json!(pending);}
    }
    // Publish only a private admission guard; never claim a receiver mute
    // from an outgoing request. Caller holds the same state mutex as settings
    // commits. Worker acquisition sets it BEFORE returning a command. Include
    // an autoplay POST that can still act, but NOT the 60s retry cooldown.
    fn publish_settings_audio_busy(&self, s: &mut Value) {
        self.publish_seek_busy(s);
        self.control_writes.publish(s);
        let busy = self.owned || self.mute_sent.is_some() || self.unmute_sent.is_some()
            || self.restore.is_some() || self.restore_until.is_some() || self.autoplay_pending();
        // Shared profile projection treats absent or malformed ownership as busy.
        // Publish an explicit false only when the worker knows it owns no audio action.
        if s[settings::AUDIO_BUSY_KEY].as_bool() != Some(busy) {
            s[settings::AUDIO_BUSY_KEY] = json!(busy);
        }
    }
    fn clear_owned(&mut self) {
        #[cfg(any(test, feature = "handoff-runtime"))]
        if self.trial_metadata_group.is_some() && (self.owned || self.mute_sent.is_some() || self.unmute_sent.is_some() || self.restore.is_some()) {
            // Expiry, reset or a manual volume-only report are not evidence
            // of restored audio; remember unresolved ownership.
            self.trial_audio_unresolved=true;
            self.trial_unmuted_serial=None;
        }
        self.owned = false;
        self.preroll_owned = false;
        self.owned_volume = None;
        self.invalidate_mute_credit();
        self.mute_sent = None;self.mute_sent_ad_started=None;
        self.unmute_sent = None;
        self.restore = None;
        self.restore_attempts_total = 0;
        self.restore_until = None;
        self.recovery_volume_matching = false;
        self.recovery_mute_admitted = false;
        self.recovery_mute_confirmed = false;
        self.recovery_grace_used = false;
        self.recovery_grace_until = None;
    }
    fn veto_reconnect_grace(&mut self) {
        // Explicitly contradictory audio evidence irrevocably disqualifies
        // this ownership episode from extension. Do not change the old
        // predeadline ownership rules or acquire ownership from this event.
        self.recovery_mute_admitted=false;
        self.recovery_mute_confirmed=false;
        self.recovery_grace_until=None;
        if self.owned {self.recovery_grace_used=true;}
    }
    fn reconnect_grace_policy_safe(&self, s:&mut Value) -> bool {
        self.control_writes.publish(s);
        auto_mute_mode(&s["policy_overrides"]) == "aggressive"
            && s["policy_overrides"]["controller_mode"] == "cooperative"
            && s["command_pending"] == false
            && s["ad_skip_pending"] == false
            && s["auto_seek_pending"] == false
            && s[super::control_writes::WRITE_BUSY] == false
            && !self.autoplay_pending() && !self.seek_write_pending()
            && self.pending.is_none() && self.pending_video.is_empty()
            && self.mute_sent.is_none()
    }
    fn maybe_arm_reconnect_grace(&mut self,s:&mut Value,controller:Option<&str>) {
        let now=Instant::now();
        let Some(original)=self.restore_until else{return;};
        // Only a real per-device receiver event from the newly bound
        // session near the original deadline; no grace on late rebind,
        // retries alone, ambiguous prior mute, or an outstanding restore.
        // The absolute cap is single-use for this ownership episode.
        if !self.owned || !self.recovery_mute_confirmed || self.recovery_grace_used
            || now >= original || original.duration_since(now)>Duration::from_secs(15)
            || !controller.is_some_and(|id| !id.is_empty() && id.len()<=128)
            || self.roster_seen && !self.recovery_roster_exact
            || self.unmute_sent.is_some() || self.restore.is_some()
            || self.audio_suppressed || !self.reconnect_grace_policy_safe(s)
        {return;}
        self.recovery_grace_used=true;
        self.recovery_grace_until=original.checked_add(Duration::from_secs(15));
    }
    fn grace_after_original(&self)->bool {
        self.recovery_grace_until.is_some()
            && self.restore_until.is_some_and(|until| Instant::now()>=until)
    }
    fn expire_restore(&mut self) {
        if self.restore_until.is_some_and(|until| Instant::now()>=until)
            && self.recovery_grace_until.is_none_or(|until| Instant::now()>=until)
        {
            self.clear_owned();
            // Ownership timed out without proof of restored audio. This
            // is NOT a claim that the TV is still muted or manually muted.
            self.state.lock().unwrap()["audio_recovery_status"]=json!("unresolved_after_reconnect");
        }
    }
    pub fn audio_urgent(&self) -> bool {
        if self.in_ad() {
            return true;
        }
        let s = self.state.lock().unwrap();
        if self.owned {
            // Pending restore, or owned mute awaiting confirmed main
            // content after an ad: both outrank a status probe.
            return self.restore.is_some()
                || (s["muted"] == true
                    && matches!(s["playback"].as_i64(), Some(0..=3)));
        }
        // Aggressive mute of idle/paused/buffering is time-sensitive too.
        auto_mute_mode(&s["policy_overrides"]) == "aggressive"
            && !self.audio_suppressed
            && s["connection"] == "connected"
            && s["muted"] == false
            && !self.main_playing(&s) && !self.early_main(&s)
            && matches!(s["playback"].as_i64(), Some(-1 | 0 | 2 | 3 | 4 | 5))
    }
    pub fn audio_waiting(&self) -> bool {
        self.mute_sent.is_some()
            || self.unmute_sent.is_some()
            || self.restore.as_ref().is_some_and(|r| r.attempts > 0)
    }
    /// A restore retry needs a fresh getVolume sample after a lost or
    /// delayed acknowledgement; ask for one instead of resending blind.
    fn restore_needs_fresh_volume(&self) -> bool {
        self.restore.as_ref().is_some_and(|r| {
            r.shared_wait.as_ref().is_none_or(|w|w.departed)
                && r.attempts > 0
                && self.volume_seq <= r.volume_seq_at_send
                && r.last_sent
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
        })
    }
    fn observe_shared_restore_roster(&mut self,s:&Value,count:usize,own_present:bool,exact_sole:bool){
        let Some(r)=self.restore.as_mut()else{return;};
        if s["policy_overrides"]["controller_mode"]!="cooperative"{return;}
        if count>1{
            if r.shared_wait.is_none()&&own_present&&self.owned&&!self.audio_suppressed&&r.attempts>0&&
                matches!(auto_mute_mode(&s["policy_overrides"]),"normal"|"aggressive")&&video(text(&s["video_id"])){
                r.shared_wait=Some(SharedRestoreWait{video:text(&s["video_id"]).into(),since:Instant::now(),
                    departed:false,playing_confirmed:None,matching_volume:false});
            }
            if let Some(w)=r.shared_wait.as_mut(){w.departed=false;w.playing_confirmed=None;w.matching_volume=false;}
        }else if let Some(w)=r.shared_wait.as_mut(){
            if count==1&&exact_sole{
                if !w.departed{
                    w.departed=true;w.playing_confirmed=None;w.matching_volume=false;
                    // Reuse the existing retry volume sequence and probe.
                    r.volume_seq_at_send=self.volume_seq;
                }
            }else{w.departed=false;w.playing_confirmed=None;w.matching_volume=false;}
        }
    }
    fn cancel_shared_restore_wait(&mut self){
        if self.restore.as_ref().is_some_and(|r|r.shared_wait.is_some()){
            self.restore=None;self.audio_suppressed=true;self.idle_unmute_rearm_volume=None;
        }
    }
    fn shared_restore_ready(&self,s:&Value)->bool{
        let Some(r)=self.restore.as_ref()else{return true;};
        let Some(w)=r.shared_wait.as_ref()else{return true;};
        w.departed&&w.playing_confirmed.is_some_and(|t|t.elapsed()<Duration::from_secs(15))&&w.since.elapsed()<Duration::from_secs(120)&&
            s["policy_overrides"]["controller_mode"]=="cooperative"&&self.recovery_roster_exact&&
            self.roster_seen&&self.screen_present&&num(&s["controller_count"])==Some(1.)&&
            s["video_id"]==w.video.as_str()&&self.main_playing(s)&&s["position_known"]==true&&
            self.main_at.is_some_and(|t|t.elapsed()<Duration::from_secs(15))&&
            self.ad.is_none()&&s["ad_active"]==false&&s["ad_skip_pending"]==false&&self.pending_video.is_empty()&&
            self.pending.is_none()&&s["command_pending"]==false&&s["auto_seek_pending"]==false&&
            s[super::control_writes::WRITE_BUSY]==false&&w.matching_volume&&self.volume_seq>r.volume_seq_at_send&&
            self.volume_at.is_some_and(|t|t.elapsed()<Duration::from_secs(5))&&
            num(&s["volume"])==Some(r.volume as f64)
    }
    pub fn awaiting_volume(&self) -> bool {
        if self.restore_needs_fresh_volume() {
            return true;
        }
        // Reconnect invalidates the last complete audio sample. A pair
        // of separate muted-only / volume-only reports is not one sample.
        if self.owned && self.restore_until.is_some()
            && self.volume_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            return true;
        }
        let s = self.state.lock().unwrap();
        if (self.owned || self.in_ad() || s["connection"] == "connected")
            && (s["mute_known"] != true || num(&s["volume"]).unwrap_or(-1.) < 0.)
        {
            return true;
        }
        // Aggressive decisions need a fresh audio sample; ask the TV
        // again instead of acting on a stale one.
        auto_mute_mode(&s["policy_overrides"]) == "aggressive"
            && s["connection"] == "connected"
            && (self.owned || !self.main_playing(&s))
            && self.volume_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
    }
    /// Loss of the receiver stream: flip to the only non-connected
    /// value at once, keeping the sanitized reason separate. Playback
    /// and Auto Mute ownership are cleared by `reset`, not here, so a
    /// bounded mute-restore window survives a reconnect.
    pub fn invalidate_command_timing(&mut self){
        self.undo.invalidate();
        self.seek_measure_at=None;self.command_measure_valid=false;
        if let Some(a)=self.ad.as_mut(){a.skip_measure_at=None;}
        let mut s=self.state.lock().unwrap();
        for k in ["seek_confirm_ms","ad_skip_confirm_ms","command_confirm_ms"]{s[k]=Value::Null;}
        s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
    }
    pub fn disconnect(&mut self, reason: &str) {
        self.clear_early_identity();
        self.playback_nonce=None;self.retired_playback_nonces.clear();
        self.buffer_sample=None;self.buffer_nonce_ready=false;
        self.invalidate_speed_anchor();
        self.recovery_volume_matching=false;
        self.recovery_grace_until=None;
        self.recovery_roster_exact=false;
        self.idle_unmute_rearm_volume = None;
        self.debug_phase("receiver_disconnected",Some(reason),None,None);
        self.invalidate_mute_credit();
        self.receiver_name = None;
        self.invalidate_command_timing();
        let mut s = self.state.lock().unwrap();
        Self::clear_receiver_name(&mut s);
        super::current_channel::invalidate(&mut s);
        self.title.invalidate("",&mut s);
        if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}
        self.segment_duration=None;self.segment_source=None;
        s["segments"]=json!([]);
        if self.speed_projection_invalid{s["position_known"]=json!(false);}
        s["connection"] = json!("disconnected");
        s["connection_reason"] = json!(reason);
        if self.journal.connection(false,reason,0){self.journal.publish(&mut s);}
    }
    /// Dedicated retry bookkeeping, never a connection state:
    /// consecutive attempts since the last proven connection and the
    /// scheduled delay before the next attempt.
    pub fn set_retry(&mut self, count: u32, wait_ms: u64, reason: &str) {
        self.clear_early_identity();
        self.playback_nonce=None;self.retired_playback_nonces.clear();
        self.buffer_sample=None;self.buffer_nonce_ready=false;
        self.invalidate_speed_anchor();
        self.recovery_volume_matching=false;
        self.recovery_grace_until=None;
        self.recovery_roster_exact=false;
        self.idle_unmute_rearm_volume = None;
        self.debug_phase("retry_scheduled",Some(reason),Some(count),Some(wait_ms));
        self.invalidate_mute_credit();
        self.receiver_name = None;
        let mut s = self.state.lock().unwrap();
        Self::clear_receiver_name(&mut s);
        super::current_channel::invalidate(&mut s);
        self.title.invalidate("",&mut s);
        if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}
        self.segment_duration=None;self.segment_source=None;
        s["segments"]=json!([]);
        if self.speed_projection_invalid{s["position_known"]=json!(false);}
        s["connection"] = json!("disconnected");
        s["connection_reason"] = json!(reason);
        s["retry_count"] = json!(count);
        s["retry_in_ms"] = json!(wait_ms);
        if self.journal.connection(false,reason,count){self.journal.publish(&mut s);}
    }
    /// Session replacement always starts unproven: disconnected until
    /// validated receiver evidence in the new session says otherwise.
    /// The last reason and retry counter survive the attempt so the UI
    /// can explain the disconnect; `retry_in_ms` 0 means an attempt
    /// is due now. Auto Mute ownership handling is unchanged.
    pub fn reset(&mut self) {
        self.clear_early_identity();
        self.playback_nonce=None;self.retired_playback_nonces.clear();
        self.buffer_sample=None;self.buffer_nonce_ready=false;
        self.speed_anchor=None;self.speed_projection_invalid=false;
        // A command outstanding at session replacement may have reached
        // the screen. Never erase that uncertainty by subsequently clearing
        // the public pending flags, then admitting a reconnect extension.
        if self.recovery_mute_confirmed {
            let state=self.state.clone();let mut s=state.lock().unwrap();
            self.control_writes.publish(&mut s);
            if s["command_pending"]!=false || s["ad_skip_pending"]!=false
                || s["auto_seek_pending"]!=false || s[super::control_writes::WRITE_BUSY]!=false
                || self.pending.is_some() || !self.pending_video.is_empty()
                || self.unmute_sent.is_some()
                || self.autoplay_pending() || self.seek_write_pending()
            {self.recovery_mute_confirmed=false;}
        }
        self.recovery_volume_matching=false;
        self.recovery_grace_until=None;
        self.recovery_roster_exact=false;
        self.selected_reason=None;
        if self.journal.reset(){self.journal.publish(&mut self.state.lock().unwrap());}
        self.receiver_name = None;
        self.invalidate_command_timing();
        self.lookup_generation=self.lookup_generation.wrapping_add(1);
        self.segment_duration=None;self.segment_source=None;
        self.lookup_diag_key.clear();
        // Reader/session replacement invalidates receiver proof but keeps an explicitly started capture.
        if let Ok(mut c) = self.debug.lock() {
            c.invalidate();
        }
        self.audio_suppressed = false;
        self.idle_unmute_rearm_volume = None;
        self.was_main = false;
        self.aggressive_attempts = 0;
        self.volume_at = None;
        self.invalidate_mute_credit();
        self.playback_at = None;
        self.content_at = None;
        self.main_at = None;
        self.early_at = None;
        // A pending restore never survives a session/epoch change; the
        // bounded owned-mute window may re-create it only from fresh
        // volume + content evidence on the reconnected same screen.
        self.restore = None;
        self.restore_attempts_total = 0;
        self.last_mute_at = None;
        self.screen_present = false;
        self.roster_seen = false;
        self.ad_started = None;
        self.last = Instant::now();
        self.retry = self.last;
        // Keep a bounded mute recovery window across consecutive failed binds.
        if self.owned && self.restore_until.is_none() {
            self.restore_until = Some(Instant::now() + Duration::from_secs(120));
        }
        self.expire_restore();
        let pending_elapsed=self.pending.as_ref().map(|(_,_,_,at)|at.elapsed().as_millis().min(u64::MAX as u128) as u64);
        self.pending = None;
        self.ad = None;
        self.seek = None; self.seek_measure_at=None;
        self.manual_deadline = None;
        // Reset can discard a command that was selected but never handed
        // to a writer. The observer of an already queued/running POST must
        // survive reset: the old writer's ticket is the only release proof.
        drop(self.autoplay_ticket.take());drop(self.seek_write_ticket.take());drop(self.control_write_ticket.take());
        self.pending_video.clear();
        self.nav = json!({});
        self.lookup_key.clear();
        #[cfg(any(test, feature = "handoff-runtime"))]
        if self.trial_metadata_group.is_some() {
            if let Some(task)=self.trial_metadata_task.as_ref() {task.stop();}
            // Drop stale results, but keep the actual task token until joined.
            self.lookup=None;
        }
        self.mute_at = None;
        if !self.owned {
            self.mute_sent = None;self.mute_sent_ad_started=None;
            self.unmute_sent = None;
        }
        let mut s = self.state.lock().unwrap();
        self.title.invalidate("",&mut s);
        if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}
        Self::clear_receiver_name(&mut s);
        super::current_channel::invalidate(&mut s);
        let reset_action=if s["command_pending"] == true {
            s["command_status"] = json!("failed");
            s["command_action"].as_str().and_then(rustwrt_cast_core::survey_diag::manual_action)
        }else{None};
        if !matches!(s["connection_reason"].as_str(), Some("offline" | "auth_error" | "network_error")) {
            s["connection_reason"] = Value::Null;
        }
        if s["retry_count"].as_u64().is_none() {
            s["retry_count"] = json!(0);
        }
        s["retry_in_ms"] = json!(0);
        s["segment_fetch_status"]=Value::Null;s["segment_fetch_ms"]=Value::Null;
        s["auto_mute_confirm_scope"]=Value::Null;s["auto_mute_confirm_ms"]=Value::Null;
        for (k,v) in json!({"duration":0,"position":0,"ad_duration":0,"ad_position":0,"ad_skip_at":null,"ad_skip_in":null,"ad_skip_estimated":false,"ad_skippable":null,"up_next":"","autoplay":null,"quality":null,"muted":false,"connection":"disconnected","ad_active":false,"ad_can_skip":false,"ad_skip_pending":false,"command_pending":false,"position_known":false,"video_id":"","title":"","author":"","has_next":false,"has_previous":false,"queue_complete":false,"queue":null,"playback":-2,"volume":-1,"mute_known":false,"segments":[],"speed":1,"auto_seek_pending":false,"controllers":[],"controller_count":null}).as_object().unwrap(){s[k]=v.clone();}
        self.publish_settings_audio_busy(&mut s);
        drop(s);
        self.debug_manual(reset_action,"session_reset",Some("session_reset"),pending_elapsed);
    }
    fn flush_statistics(&mut self) {
        if !self.stats_dirty {return;}
        self.stats_retry=Instant::now();
        if let Some(stats)=&self.stats {
            let canonical=stats.value();
            if save(&self.stats_path,&canonical).is_ok(){
                self.stats_dirty=false;
                // Canonical schema1 remains durable and rollback compatible;
                // optional local history is written only on actual delta, not
                // UI polling. Failed sidecar write cannot hold up handoff or
                // lose lifetime counters; next load conservatively marks partial.
                if save(&statistics::local_path(&self.stats_path),&stats.local_value(&canonical)).is_err(){
                    eprintln!("Unable to save local statistics history");
                }
            }else{eprintln!("Unable to save statistics");}
        }
    }
    fn record(&mut self,s:&mut Value,kind:&str,seconds:f64){
        if s["policy_overrides"]["statistics"]!="1" {return;}
        let Some(delta)=statistics::Counts::event(kind,seconds)else{return;};
        self.session.add(delta);
        if let Some(stats)=self.stats.as_mut(){if stats.record_at(delta,statistics::utc_now()){self.stats_dirty=true;}}
        self.stats_visible=None;self.flush_statistics();
    }
    pub(super) fn refresh_statistics(&mut self){
        self.flush_receiver_name();
        let state=self.state.clone();let mut s=state.lock().unwrap();
        // Refresh private reservation even when statistics/visibility have
        // not changed. An old canceled writer may finish while disconnected.
        self.publish_settings_audio_busy(&mut s);
        let visible=s["policy_overrides"]["statistics"]=="1";
        let cal=statistics::Calendar::current();
        let day=self.stats.as_ref().and_then(|v|v.calendar_stamp(cal));
        if visible&&self.stats_dirty&&self.stats_retry.elapsed()>=Duration::from_secs(30){self.flush_statistics();}
        if self.stats_visible==Some(visible)&&self.stats_day==day{return;}
        self.stats_visible=Some(visible);self.stats_day=day;
        if visible{
            s["segment_stats"]=self.session.public();
            s["lifetime_stats"]=self.stats.as_ref().map(|v|v.total().public()).unwrap_or(Value::Null);
            s["period_stats"]=self.stats.as_ref().map(|v|v.calendar_periods(cal)).unwrap_or(Value::Null);
        }else{s["segment_stats"]=Value::Null;s["lifetime_stats"]=Value::Null;s["period_stats"]=Value::Null;}
    }
    fn clear_early_identity(&mut self){
        if self.early_identity.take().is_some(){self.early_at=None;}
        if let Some(a)=self.ad.as_mut(){a.early_positive_at=None;a.early_hint_at=None;}
    }
    fn finish_ad(&mut self, s: &mut Value, skipped: bool, explicit_end:bool) {
        self.restore = None;
        self.early_identity=None;
        if let Some(mut a) = self.ad.take() {
            self.title.finish_ad_content(a.epoch_started,a.content_hint.as_deref());
            // A hint can cross only an independently accepted explicit ad
            // end. It cannot cause that end, change the reorder guard, or
            // renew from a stopped-only/orphan event.
            if explicit_end&&s["policy_overrides"]["early_audio_restore"]=="1"&&
                matches!(auto_mute_mode(&s["policy_overrides"]),"normal"|"aggressive"){
                if let (Some(id),Some(positive),Some(observed))=(a.content_hint.take(),a.early_positive_at,a.early_hint_at){
                    let now=Instant::now();
                    let until=(positive+Duration::from_secs(15)).min(observed+Duration::from_secs(15)).min(now+Duration::from_secs(5));
                    if video(&id)&&now<until{self.early_identity=Some((id,until));}
                }
            }
            if skipped && a.attempts > 0 {
                if let Some(at)=a.skip_measure_at.filter(|t|t.elapsed()<Duration::from_secs(7)){s["ad_skip_confirm_ms"]=json!(at.elapsed().as_millis() as u64);}
                self.record(
                    s,
                    "ad_skips",
                    a.duration - a.pos - a.sample_at.elapsed().as_secs_f64(),
                )
            }
        }
        self.ad_started=None;
        if self.owned && self.mute_sent.is_none() {
            self.mute_at = None;
        }
        s["ad_position"] = json!(0);
        s["ad_duration"] = json!(0);
        s["ad_skip_at"] = Value::Null;
        s["ad_skip_in"] = Value::Null;
        s["ad_skip_estimated"] = json!(false);
        s["ad_active"] = json!(false);
        s["ad_skip_pending"] = json!(false);
        s["ad_can_skip"] = json!(false);
        s["ad_skippable"] = Value::Null;
        s["position_known"] = json!(false);
        self.invalidate_speed_anchor_in(s);
        s["playback"] = json!(0);
    }
    // Only the well-known URL-safe 16-character CPN form is recognized.
    // Other, absent and malformed values keep the legacy event path.
    // Never inspect CPN on ad, volume, roster or other non-content events.
    fn content_playback_nonce<'a>(name:&str,d:&'a Value)->Option<&'a str>{
        if !matches!(name,"nowPlaying"|"onStateChange") ||
            num(&d["state"]).is_some_and(|n|(1080. ..=1085.).contains(&n)) ||
            (!d["adState"].is_null()&&num(&d["adState"])!=Some(0.)) ||
            !d["adCurrentTime"].is_null() || !d["adDuration"].is_null() ||
            !(d["adVideoId"].is_null()||d["adVideoId"]=="") ||
            !(d["adId"].is_null()||d["adId"]=="") {return None;}
        d["cpn"].as_str().filter(|v|v.len()==16&&v.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-'||b==b'_'))
    }
    fn reject_playback_nonce(&self,name:&str,d:&Value)->bool{
        let Some(n)=Self::content_playback_nonce(name,d) else{return false;};
        if self.retired_playback_nonces.iter().any(|v|v==n){return true;}
        let Some((active,id))=self.playback_nonce.as_ref() else{return false;};
        let reported=text(&d["videoId"]);
        if active==n {video(reported)&&reported!=id}
        else {
            // An idless different nonce cannot positively identify the
            // current playback instance. Wait for an explicit media sample.
            !video(reported)
        }
    }
    fn retire_playback_nonce(&mut self){
        if let Some((n,_))=self.playback_nonce.take(){
            const MAX_RETIRED:usize=16;
            self.retired_playback_nonces.push_back(n);
            while self.retired_playback_nonces.len()>MAX_RETIRED{self.retired_playback_nonces.pop_front();}
        }
    }
    fn observe_playback_nonce(&mut self,name:&str,d:&Value){
        if !matches!(name,"nowPlaying"|"onStateChange"){return;}
        let state=self.state.clone();
        let s=state.lock().unwrap();
        let id=text(&s["video_id"]);
        // Actual accepted media changes retire prior proof even when
        // the new receiver notification has no usable nonce.
        if self.playback_nonce.as_ref().is_some_and(|(_,old)|old!=id){self.retire_playback_nonce();}
        let Some(n)=Self::content_playback_nonce(name,d) else{return;};
        let reported=text(&d["videoId"]);
        let code=num(&d["state"]);
        // No binding on a playlist-only, incomplete, ad, or otherwise
        // unaccepted receiver event. Only an explicit accepted main-video
        // sample can establish a new playback instance.
        if name!="nowPlaying" || !video(reported) || reported!=id ||
            !matches!(code,Some(1.)|Some(2.)) || num(&s["playback"])!=code ||
            self.ad.is_some() || s["ad_active"]!=false ||
            s["position_known"]!=true || !self.pending_video.is_empty() ||
            !num(&d["currentTime"]).zip(num(&d["duration"])).is_some_and(|(pos,dur)|
                pos>=0.&&dur>0.&&pos<=dur&&self.pos==pos) {return;}
        if self.playback_nonce.as_ref().is_some_and(|(old,old_id)|old==n&&old_id==id){return;}
        // A same-video restart with a new, positively bound playback
        // instance cannot discharge an old shared restore episode. A
        // legacy absent nonce does not invent a generation transition.
        if self.playback_nonce.as_ref().is_some_and(|(old,_)|old!=n){
            self.cancel_shared_restore_wait();
        }
        self.retire_playback_nonce();
        self.playback_nonce=Some((n.into(),id.into()));
    }
    fn clear_buffer(&mut self,s:&mut Value){
        self.buffer_sample=None;
        if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}
    }
    fn buffer_ready(&self,s:&Value)->bool{
        s["connection"]=="connected"&&s["playback"]==1&&s["position_known"]==true
            &&self.ad.is_none()&&s["ad_active"]==false&&self.pending_video.is_empty()
            &&self.pending.is_none()&&s["command_pending"]==false&&s["auto_seek_pending"]==false&&self.seek.is_none()&&!self.seek_write_pending()
            &&self.playback_nonce.as_ref().is_some_and(|(_,id)|s["video_id"]==id.as_str())
    }
    fn observe_buffer(&mut self,name:&str,d:&Value){
        // Only a complete accepted content sample can publish. Missing
        // loadedTime/CPN never means that the video is fully buffered.
        if !matches!(name,"nowPlaying"|"onStateChange"){return;}
        let state=self.state.clone();let s=state.lock().unwrap();
        if !matches!(num(&d["state"]),Some(1.|2.))||s["command_pending"]!=false||
            s["auto_seek_pending"]!=false||self.pending.is_some()||self.seek.is_some()||
            self.seek_write_pending()||self.speed_projection_invalid||!self.pending_video.is_empty()||
            self.ad.is_some()||s["ad_active"]!=false{
            self.buffer_nonce_ready=false;return;
        }
        drop(s);
        let Some(nonce)=Self::content_playback_nonce(name,d)else{self.buffer_nonce_ready=false;return;};
        let Some((active,id))=self.playback_nonce.as_ref()else{self.buffer_nonce_ready=false;return;};
        if nonce!=active||d.get("videoId").is_some_and(|v|v.as_str()!=Some(id.as_str())){
            self.buffer_nonce_ready=false;return;
        }
        // A new explicit current sample restores proof after ambiguous
        // content or navigation. Never extend it from a stale idless nonce.
        if d.get("videoId").is_some()&&matches!(num(&d["state"]),Some(1.|2.)){
            let state=self.state.clone();let s=state.lock().unwrap();
            self.buffer_nonce_ready=s["video_id"]==id.as_str()&&self.ad.is_none()&&s["ad_active"]==false
                &&self.pending_video.is_empty()&&num(&d["currentTime"]).zip(num(&d["duration"]))
                    .is_some_and(|(p,d)|p>=0.&&d>0.&&p<=d&&self.pos==p);
        }
        if !self.buffer_nonce_ready||num(&d["state"])!=Some(1.){return;}
        let Some((pos,loaded,duration))=num(&d["currentTime"]).zip(num(&d["loadedTime"]))
            .zip(num(&d["duration"])).map(|((p,l),d)|(p,l,d))else{return;};
        if pos<0.||duration<=0.||loaded<pos||loaded>duration||self.pos!=pos{return;}
        let state=self.state.clone();let mut s=state.lock().unwrap();
        if !self.buffer_ready(&s)||self.sample.elapsed()>=Duration::from_secs(15)
            ||num(&s["duration"])!=Some(duration){return;}
        self.buffer_sample=Some((self.sample,loaded));
        s["buffered_fraction"]=json!(loaded/duration);
    }
    fn expire_buffer(&mut self,s:&mut Value,now:Instant,pos:f64){
        if s["command_pending"]!=false||s["auto_seek_pending"]!=false||self.pending.is_some()
            ||self.seek.is_some()||self.seek_write_pending()||self.speed_projection_invalid
            ||!self.pending_video.is_empty()||self.ad.is_some()||s["ad_active"]!=false
            ||!matches!(num(&s["playback"]),Some(1.|2.)){self.buffer_nonce_ready=false;}
        if self.buffer_sample.is_some_and(|(at,loaded)|
            now.saturating_duration_since(at)>=Duration::from_secs(15)||!pos.is_finite()||pos>loaded)
            ||(self.buffer_sample.is_some()&&(!self.buffer_ready(s)||s.get("buffered_fraction").is_none()))
        {self.clear_buffer(s);}
    }
    pub fn event(&mut self, name: &str, d: &Value){self.event_from_session(name,d,None)}
    pub fn event_from_session(&mut self,name:&str,d:&Value,controller:Option<&str>){
        if !valid_receiver_event(name, d) {
            if name=="onVolumeChanged" {self.veto_reconnect_grace();}
            return;
        }
        if self.reject_playback_nonce(name,d){return;}
        self.apply_event(name, d,controller);
        self.observe_playback_nonce(name,d);
        self.observe_buffer(name,d);
        self.confirm(name, d);
    }
    fn apply_event(&mut self, name: &str, d: &Value,controller:Option<&str>) {
        let state = self.state.clone();
        let mut s = state.lock().unwrap();
        let id = text(&d["videoId"]);
        let code = num(&d["state"]).unwrap_or(-99.) as i32;
        if receiver_evidence(name, d) {
            self.last = Instant::now();
            if s["connection"] != "connected" {
                self.maybe_arm_reconnect_grace(&mut s,controller);
                Self::publish_receiver_name(&self.receiver_name, &mut s);
                self.remember_receiver_name(&mut s);
            }
            s["connection"] = json!("connected");
            s["connection_reason"] = Value::Null;
            s["retry_count"] = json!(0);
            s["retry_in_ms"] = Value::Null;
            if self.journal.connection(true,"",0){self.journal.publish(&mut s);}
            if name == "onVolumeChanged" {
                // Only a complete audio sample (muted + volume) is
                // fresh audio evidence for an audio decision.
                if flag(&d["muted"]).is_some()
                    && num(&d["volume"]).is_some_and(|v| (0. ..=100.).contains(&v))
                {
                    self.volume_at = Some(Instant::now());
                }
            } else if ["state", "adState"].iter().any(|k| {
                num(&d[k]).is_some_and(|n| {
                    n.fract() == 0. && ((-2. ..=5.).contains(&n) || (1080. ..=1085.).contains(&n))
                })
            }) {
                // Playback-state evidence only; a currentTime-only,
                // roster or heartbeat frame does not refresh this.
                self.playback_at = Some(Instant::now());
            }
        }
        // Clear in the same locked event update before any state transition.
        // A complete current CPN sample may republish after nonce binding.
        if matches!(name,"nowPlaying"|"onStateChange"|"adPlaying"|"onAdStateChange")||matches!(code,1081|1082){
            self.clear_buffer(&mut s);
            if matches!(name,"adPlaying"|"onAdStateChange")||!matches!(num(&d["state"]),Some(1.|2.)){
                self.buffer_nonce_ready=false;
            }
        }
        let ad_code = num(&d["adState"]).unwrap_or(code as f64) as i32;
        if name == "onAdStateChange" && matches!(ad_code, 0 | 1082) || code == 1082 {
            self.early_at = None;
            // Keep existing end handling, but an explicitly different
            // ad identifier cannot carry the prior epoch's identity hint.
            // The existing legacy finish path intentionally remains
            // unchanged. Its integer casts or auxiliary event names must
            // not qualify the NEW identity shortcut.
            let end_value=|key:&str|matches!(num(&d[key]),Some(0.|1082.));
            let compatible_end=|key:&str|d[key].is_null()||end_value(key);
            let explicit_end=receiver_evidence(name,d)&&match name{
                "onAdStateChange"=>(end_value("adState")||end_value("state"))&&
                    compatible_end("adState")&&compatible_end("state"),
                "nowPlaying"|"onStateChange"=>num(&d["state"])==Some(1082.)&&compatible_end("adState"),
                _=>false,
            };
            let matching_end=explicit_end&&self.ad.as_ref().is_some_and(|a|
                ["adVideoId","adId"].iter().all(|key|d[*key].is_null()||d[*key]==""||d[*key]==a.id.as_str()));
            self.finish_ad(&mut s, ad_code == 1082 || code == 1082,matching_end);
            return;
        }
        let embedded = matches!(name, "nowPlaying" | "onStateChange")
            && (ad_code == 1081
                || (ad_code == 1
                    && !text(&d["adVideoId"]).is_empty()
                    && num(&d["adCurrentTime"]).is_some()));
        if matches!(name, "adPlaying" | "onAdStateChange") || code == 1081 || embedded {
            self.early_at = None;
            if name == "onAdStateChange"
                && self.ad.is_none()
                && ad_code == -99
                && flag(&d["isSkipEnabled"]) != Some(true)
            {
                return;
            }
            self.undo.invalidate();s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
            let aid = d["adVideoId"]
                .as_str()
                .or(d["adId"].as_str())
                .or_else(|| {
                    if name == "adPlaying" {
                        d["videoId"].as_str()
                    } else {
                        None
                    }
                })
                .unwrap_or("");
            if self
                .ad
                .as_ref()
                .is_none_or(|a| !aid.is_empty() && !a.id.is_empty() && a.id != aid)
            {
                super::current_channel::invalidate(&mut s);
                self.clear_early_identity();
                self.title.begin_ad_content();
                // A new ad epoch cancels any pending restore; the
                // owned mute itself is re-evaluated for this ad.
                self.restore = None;
                self.ad_started = Some(Instant::now());
                s["ad_first_event"] = json!(name);
                s["ad_first_position_ms"] = json!(num(&d["adCurrentTime"])
                    .or_else(|| if name == "adPlaying" && code != 1081 {
                        num(&d["currentTime"])
                    } else {
                        None
                    })
                    .filter(|v| *v >= 0.)
                    .map(|v| (v * 1000.).round() as u64));
                s["ad_mute_ms"] = Value::Null;
                s["auto_mute_confirm_scope"]=Value::Null;s["auto_mute_confirm_ms"]=Value::Null;
                s["ad_skip_confirm_ms"]=Value::Null;
                s["ad_dispatch_ms"] = Value::Null;
                s["ad_mute_attempts"] = json!(0);
                s["ad_mute_reason"] = json!("eligible");
                s["ad_mute_blocked_count"] = json!(0);
                s["ad_mute_eligible_ms"] = Value::Null;
                s["ad_skip_dispatch_ms"] = Value::Null;
                s["ad_volume_age_ms"] = Value::Null;
                s["ad_playback_age_ms"] = Value::Null;
                s["ad_restore_ms"] = Value::Null;
                self.ad = Some(Ad {
                    id: aid.into(),
                    attempts: 0,
                    at: Instant::now(),
                    epoch_started: Instant::now(),
                    sample_at: Instant::now(),
                    skip_sent_at: None,
                    skip_measure_at: None,
                    main_video_id: text(&s["video_id"]).into(),
                    content_hint: None,
                    early_positive_at: None,early_hint_at: None,
                    block_reason: "eligible",
                    pos: 0.,
                    duration: 0.,
                    manual: false,
                    mute_counted: false,
                    mute_ad_observed: false,
                    positive_ad_at: None,
                });
                s["ad_can_skip"] = json!(false);
                s["ad_skip_pending"] = json!(false);
                s["ad_skippable"] = Value::Null;
            }
            // A verified ad frame is current playback evidence even
            // when it carries only adState/skip fields, not state.
            self.playback_at = Some(Instant::now());
            let a = self.ad.as_mut().unwrap();
            a.mute_ad_observed |= receiver_evidence(name, d);
            // Match existing explicit ad evidence; an anonymous/unknown
            // auxiliary ad frame alone does not unlock the preroll gate.
            let reported_ad_state = num(&d["adState"]);
            let reported_state = num(&d["state"]);
            // Explicit adState takes precedence; state is a fallback
            // only when adState is absent. Other ad-state markers in
            // state (1080..1085) cannot corroborate a positive adState.
            // Revoke only this navigation exception's proof: do not
            // invent end/skip semantics or change ordinary ad handling.
            let explicit_ad_state = if !d["adState"].is_null() { reported_ad_state } else { reported_state };
            let has_explicit_state = !d["adState"].is_null() || !d["state"].is_null();
            let contradicts_positive = (has_explicit_state
                && explicit_ad_state != Some(1.) && explicit_ad_state != Some(1081.))
                || reported_state.is_some_and(|n|
                    n.fract() == 0. && (1080. ..=1085.).contains(&n) && n != 1081.);
            if contradicts_positive {
                a.positive_ad_at = None;
            } else if receiver_evidence(name, d)
                && (explicit_ad_state == Some(1.) || explicit_ad_state == Some(1081.))
            {
                a.positive_ad_at = self.playback_at;
            }
            if !aid.is_empty() {
                a.id = aid.into()
            }
            // Positive identity evidence must explicitly identify this ad
            // in the same reader/epoch. A subsequent stopped report may
            // supply the content ID but cannot itself prove end or timing.
            let coherent=!aid.is_empty()&&a.id==aid&&receiver_evidence(name,d)&&
                [d["adVideoId"].as_str(),d["adId"].as_str()].into_iter().flatten().any(|v|v==aid);
            let positive_identity=coherent&&!contradicts_positive&&matches!(explicit_ad_state,Some(1.|1081.));
            let stopped_identity=coherent&&explicit_ad_state==Some(0.)&&
                (d["state"].is_null()||reported_state==Some(0.));
            if positive_identity{a.early_positive_at=Some(Instant::now());}
            else if contradicts_positive&&!stopped_identity{a.early_positive_at=None;a.early_hint_at=None;}
            if let Some(v) = num(&d["adCurrentTime"]).or_else(|| {
                if code != 1081 && !embedded {
                    num(&d["currentTime"])
                } else {
                    None
                }
            }) {
                a.pos = v;
                a.sample_at = Instant::now();
            }
            if let Some(v) = num(&d["adDuration"]).or_else(|| {
                if code != 1081 && !embedded {
                    num(&d["duration"])
                } else {
                    None
                }
            }) {
                a.duration = v;
            }
            if let Some(b) = flag(&d["isSkippable"]) {
                s["ad_skippable"] = json!(b)
            }
            if let Some(b) = flag(&d["isSkipEnabled"]) {
                s["ad_can_skip"] = json!(b);
                if b {
                    s["ad_skippable"] = json!(true)
                }
            }
            Self::ad_snapshot(&mut s, a);
            s["ad_active"] = json!(true);
            // Never substitute this field for current video identity or
            // the ad's own ID. Only explicit positive adPlaying can spend
            // the existing optional metadata budget. Unknown/stopped
            // observations may corroborate identity, never timing.
            if name=="adPlaying"{
                let hint=d["contentVideoId"].as_str().filter(|v|video(v)&&*v!=aid)
                    .filter(|v|!aid.is_empty()&&a.id==aid&&(self.pending_video.is_empty()||self.pending_video==*v));
                let conflict=a.content_hint.is_some()&&hint!=a.content_hint.as_deref();
                if hint!=a.content_hint.as_deref(){self.title.cancel_ad_content();a.content_hint=hint.map(str::to_owned);}
                a.early_hint_at=if hint.is_some()&&!conflict&&(positive_identity||stopped_identity)&&
                    a.early_positive_at.is_some_and(|t|t.elapsed()<Duration::from_secs(15))
                    &&self.pending.is_none()&&s["command_pending"]==false{Some(Instant::now())}else{None};
                let positive=receiver_evidence(name,d)&&!contradicts_positive&&
                    matches!(explicit_ad_state,Some(1.|1081.))&&a.positive_ad_at.is_some_and(|t|t.elapsed()<Duration::from_secs(15));
                if let Some(hint)=hint.filter(|_|positive&&self.pending.is_none()&&s["command_pending"]==false){
                    self.title.observe_ad_content(hint,&s,a.epoch_started,true,
                        #[cfg(any(test,feature="handoff-runtime"))] self.trial_metadata_group.as_ref());
                    self.title.poll_ad_content(&s,a.epoch_started,true);
                }else{self.title.cancel_ad_content();}
            }else if contradicts_positive{self.title.cancel_ad_content();a.content_hint=None;a.early_hint_at=None;}
            self.credit_muted_ad(&mut s);
            s["playback"] = json!(1081);
            s["position_known"] = json!(false);
            self.invalidate_speed_anchor_in(&mut s);
            self.seek = None; self.seek_measure_at=None;
            return;
        }
        match name {
            "nowPlaying" | "onStateChange" => {
                if let Some(a) = &self.ad {
                    // Missing explicit ad-end: a confirmed return to
                    // the known main video after our skip, or at the
                    // known ad duration, is strong transition
                    // evidence. Otherwise keep the 6s reorder guard,
                    // measured from the immutable ad epoch, never
                    // from the latest ad-position sample.
                    let strong_main = id == a.main_video_id
                        && (a.skip_sent_at.is_some()
                            || (a.duration > 0. && a.pos >= a.duration - 1.));
                    if (!strong_main && a.epoch_started.elapsed().as_secs() < 6)
                        || !video(id)
                        || id == a.id
                        || code != 1
                    {
                        return;
                    }
                    self.finish_ad(&mut s, false,false)
                }
                self.title.reconcile_ad_current(id);
                if self.restore.as_ref().and_then(|r|r.shared_wait.as_ref()).is_some_and(|w|video(id)&&w.video!=id){
                    self.cancel_shared_restore_wait();
                }else if code!=-99&&code!=1{
                    if let Some(w)=self.restore.as_mut().and_then(|r|r.shared_wait.as_mut()){w.playing_confirmed=None;}
                }
                if video(id) && s["video_id"] == id && self.pending_video == id {
                    self.pending_video.clear();
                    self.nav = json!({});
                }
                if d["videoId"].is_string() && s["video_id"] != id {
                    super::current_channel::invalidate(&mut s);
                    self.undo.invalidate();s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
                    s["video_id"] = json!(id);
                    s["title"] = json!("");
                    s["author"] = json!("");
                    self.title.invalidate(id,&mut s);
                    s["segments"] = json!([]);
                    s["position_known"] = json!(false);
                    s["duration"] = json!(0);
                    s["seek_end"] = json!(0);
                    s["seek_start"] = json!(0);
                    self.pos = 0.;
                    self.invalidate_speed_anchor_in(&mut s);
                    self.seek = None; self.seek_measure_at=None;
                    for (k, key) in [("has_next", "hasNext"), ("has_previous", "hasPrevious")] {
                        s[k] =
                            json!(self.pending_video == id && flag(&self.nav[key]) == Some(true));
                    }
                    self.pending_video.clear();
                    self.nav = json!({});
                    self.lookup_key.clear();self.lookup_diag_key.clear();
                    self.lookup_generation=self.lookup_generation.wrapping_add(1);
                    self.segment_duration=None;self.segment_source=None;
                    s["segment_fetch_status"]=Value::Null;s["segment_fetch_ms"]=Value::Null;
                    s["seek_confirm_ms"]=Value::Null;s["ad_skip_confirm_ms"]=Value::Null;s["command_confirm_ms"]=Value::Null;
                    if !self.pending.as_ref().is_some_and(|(r,_,_,_)|matches!(text(&r["action"]),"next"|"previous"|"play_video")){self.command_measure_valid=false;}
                }
                // A same-ID receiver frame after reconnect may reinitialize
                // foreground metadata; volume-only heartbeats cannot.
                if receiver_evidence(name,d)&&video(id)&&self.ad.is_none()&&s["ad_active"]==false{
                    self.title.observe_current(id,&mut s);
                }
                if let Some(pos) = num(&d["currentTime"]).filter(|pos|!self.speed_projection_invalid||
                    (*pos>=0.&&receiver_evidence(name,d)&&video(id)&&s["video_id"]==id&&self.pending_video.is_empty())) {
                    // Explicit same-video non-ad receiver report, independent
                    // of transport result arrival order.
                    let explicit=video(id)&&s["video_id"]==id&&matches!(code,1|2)&&self.ad.is_none()&&s["ad_active"]==false;
                    if explicit{self.undo.observe_auto(super::segment_undo::Epoch(self.lookup_generation),id,pos,super::segment_undo::now_ms(),true);}
                    if let Some((from, to, at)) = self.seek {
                        if pos >= to - 0.5
                            && pos <= to + 3.
                            && from + at.elapsed().as_secs_f64() < to - 0.5
                        {
                            if let Some(at)=self.seek_measure_at.take().filter(|t|t.elapsed()<Duration::from_secs(5)){s["seek_confirm_ms"]=json!(at.elapsed().as_millis() as u64);}
                            self.record(&mut s, "skips", to - from);
                            self.seek = None; self.seek_measure_at=None;
                        }
                    }
                    self.pos = pos;
                    self.sample = Instant::now();
                    self.speed_anchor=None;self.speed_projection_invalid=false;
                    s["position_known"] = json!(true);
                }
                if code != -99 {
                    if code!=1{self.invalidate_speed_anchor_in(&mut s);}
                    s["playback"] = json!(code);
                }
                // Accepted explicit main buffering can identify the
                // exact ad-content display candidate, never playback or
                // an ad-end, channel, SponsorBlock or audio permission.
                if num(&d["state"])==Some(3.)&&receiver_evidence(name,d)&&video(id)&&s["video_id"]==id&&
                    self.ad.is_none()&&s["ad_active"]==false&&self.pending_video.is_empty()&&
                    (d["adState"].is_null()||num(&d["adState"])==Some(0.))&&
                    d["adCurrentTime"].is_null()&&d["adDuration"].is_null()&&
                    (d["adVideoId"].is_null()||d["adVideoId"]=="")&&(d["adId"].is_null()||d["adId"]==""){
                    self.title.confirm_ad_buffering(id,&mut s);
                }
                // Current-channel proof must be tied to an explicit, positive
                // non-ad receiver frame, not title/author or position alone.
                if matches!(code,1|2)&&receiver_evidence(name,d)&&video(id)&&s["video_id"]==id&&
                    num(&d["currentTime"]).is_some_and(|v|v.is_finite()&&v>=0.)&&s["ad_active"]==false&&self.pending_video.is_empty() {
                    // A delayed report of the previously playing video
                    // cannot renew either quick-add proof during navigation.
                    super::current_channel::confirm(&mut s);
                    self.title.confirm_current(id,&mut s);
                    if code==1{
                        if let Some(w)=self.restore.as_mut().and_then(|r|r.shared_wait.as_mut()){
                            if w.departed&&w.video==id{w.playing_confirmed=Some(Instant::now());}
                        }
                    }
                }
                // Only an explicit same-frame main video identity, valid
                // position and duration can qualify early restore. Never
                // extrapolate from previous media, an idle state, a timer,
                // incomplete state events. Exact previously observed
                // content identity may replace stale marker negatives only
                // after the existing explicit ad-end path.
                if code != -99 || d["videoId"].is_string() {
                    if self.early_identity.as_ref().is_some_and(|(_,until)|Instant::now()>=*until){
                        self.clear_early_identity();
                    }
                    let exact_identity=self.early_identity.as_ref().is_some_and(|(expected,_)|expected==id);
                    let identity_evidence=if exact_identity{
                        // Actual active or contradictory ad state still
                        // blocks early restore. Stale identifiers/position
                        // can remain in an otherwise non-ad state3 report.
                        self.ad.is_none()&&s["ad_active"]==false&&self.pending.is_none()&&
                            self.pending_video.is_empty()&&s["command_pending"]==false&&s["auto_seek_pending"]==false&&
                            self.seek.is_none()&&!self.seek_write_pending()&&
                            (d["adState"].is_null()||matches!(num(&d["adState"]),Some(0.|1082.)))&&
                            // Existing CPN parsing intentionally ignores
                            // ad-marked frames. Do not use relaxed display
                            // identity to revive a retired/contradictory CPN.
                            (d["cpn"].is_null()||d["cpn"].as_str().is_some_and(|n|
                                n.len()==16&&n.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-'||b==b'_')&&
                                !self.retired_playback_nonces.iter().any(|old|old==n)&&
                                self.playback_nonce.as_ref().is_none_or(|(active,video_id)|active!=n||video_id==id)))
                    }else{
                        // Full unchanged fallback for absent, invalid,
                        // expired or mismatching content identity.
                        (d["adState"].is_null() || num(&d["adState"]) == Some(0.))
                            && d["adCurrentTime"].is_null()
                            && (d["adVideoId"].is_null() || d["adVideoId"] == "") && (d["adId"].is_null() || d["adId"] == "")
                    };
                    let complete_buffer = name == "nowPlaying" && num(&d["state"]) == Some(3.) && receiver_evidence(name, d)
                        && video(id) && s["video_id"] == id
                        && matches!(auto_mute_mode(&s["policy_overrides"]), "normal" | "aggressive")
                        && s["policy_overrides"]["early_audio_restore"] == "1"
                        && identity_evidence
                        && num(&d["currentTime"]).zip(num(&d["duration"]))
                            .is_some_and(|(pos,dur)| pos.is_finite() && dur.is_finite()
                                && pos >= 0. && dur > 0. && pos <= dur)
                    ;
                    if complete_buffer {
                        self.early_at = Some(Instant::now());
                    } else if code != 3 || d["videoId"].is_string()
                        || !d["adState"].is_null() || !d["adCurrentTime"].is_null()
                        || !(d["adVideoId"].is_null() || d["adVideoId"] == "") || !(d["adId"].is_null() || d["adId"] == "")
                    {
                        self.early_at = None;
                    }
                }
                if self.early_identity.as_ref().is_some_and(|(expected,_)|video(id)&&expected!=id){
                    self.early_identity=None;
                }
                if matches!(code, 1 | 2) {
                    self.early_identity=None;
                    self.content_at = Some(Instant::now());
                    if code == 1 && video(text(&s["video_id"])) {
                        self.main_at = Some(Instant::now());
                    }
                }
                if let Some(n) = num(&d["duration"]) {
                    s["duration"] = json!(n);
                    s["seek_end"] = json!(n);
                    // Only an explicit positive main-video frame of this
                    // exact identity may establish duration compatibility.
                    // Missing/zero/malformed duration does not revoke an
                    // already confirmed sample for the same generation.
                    if n>0.&&matches!(num(&d["state"]),Some(1.|2.))&&receiver_evidence(name,d)
                        &&video(id)&&s["video_id"]==id&&self.pending_video.is_empty()
                        &&self.ad.is_none()&&s["ad_active"]==false
                        &&(d.get("currentTime").is_none()||num(&d["currentTime"]).is_some_and(|v|v>=0.&&v<=n))
                    {self.observe_segment_duration(&mut s,n);}
                }
                for (k, key) in [
                    ("seek_start", "seekableStartTime"),
                    ("seek_end", "seekableEndTime"),
                ] {
                    if let Some(n) = num(&d[key]) {
                        s[k] = json!(n)
                    }
                }
            }
            "onVolumeChanged" => {
                let volume = num(&d["volume"]).filter(|v| (0. ..=100.).contains(v));
                if let Some(vol) = volume {
                    s["volume"] = json!(vol as i64)
                }
                let muted = flag(&d["muted"]);
                if let Some(r)=self.restore.as_mut(){
                    if let Some(w)=r.shared_wait.as_mut(){
                        // The authoritative wire sample, not the lossy
                        // integer status projection, must match the restore.
                        w.matching_volume=w.departed&&muted==Some(true)&&volume==Some(r.volume as f64);
                        if !w.matching_volume{r.volume_seq_at_send=self.volume_seq;}
                    }
                }
                // Missing fields are partial evidence and cannot authorize
                // recovery; explicitly malformed, fractional or different
                // volume is contradictory evidence and must never be
                // repaired by a later matching sample. In particular the
                // legacy integer projection of 42.5 to 42 is not equality.
                let exact_volume=volume.is_some_and(|v|v.fract()==0. && Some(v as i64)==self.owned_volume);
                if self.owned && ((d.get("volume").is_some() && !exact_volume)
                    || (d.get("muted").is_some() && muted.is_none()))
                {self.veto_reconnect_grace();}
                self.recovery_volume_matching=self.owned && muted==Some(true) && exact_volume;
                // An actual unmuted observation ends the candidate's
                // old mute proof even when legacy ownership intentionally
                // survives a delayed restore ACK across an immediately
                // following advertisement. Only a new admitted mute and
                // matching full ACK may reopen this extension later.
                if muted==Some(false) && self.recovery_mute_confirmed {
                    self.veto_reconnect_grace();
                }
                if let Some(previous) = self.idle_unmute_rearm_volume {
                    if muted == Some(true)
                        || volume.is_some_and(|v| v != previous as f64)
                    {
                        self.idle_unmute_rearm_volume = None;
                    }
                }
                // Partial samples never refresh statistical evidence.
                if volume.is_none() || muted.is_none() { self.mute_credit_at = None; }
                if self.owned && volume.is_some()
                    && volume != self.owned_volume.map(|v| v as f64) {
                    self.invalidate_mute_credit();
                }
                // Statistics pending time is independent of the functional
                // mute acknowledgement, which also accepts muted-only events.
                let matching_full = muted == Some(true) && self.owned
                    && volume == self.owned_volume.map(|v| v as f64) && volume.is_some();
                let credit_ack = matching_full
                    && self.mute_credit_pending_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
                    && self.unmute_sent.is_none() && self.restore.is_none();
                if muted.is_none() {
                    // A changed volume alone is still manual/shared
                    // intervention against a pending restore (or
                    // sample-exact Aggressive ownership): relinquish
                    // now instead of waiting for a muted field. It
                    // is not a complete sample, so it never advances
                    // volume_seq or opens a restore retry.
                    if let Some(vol) = volume.map(|v| v as i64) {
                        let restore_intervention = self
                            .restore
                            .as_ref()
                            .is_some_and(|r| vol != r.volume);
                        let aggressive_intervention = self.owned
                            && auto_mute_mode(&s["policy_overrides"]) == "aggressive"
                            && self.owned_volume.is_some_and(|owned| vol != owned);
                        if restore_intervention || aggressive_intervention {
                            self.clear_owned();
                            self.audio_suppressed = true;
                            self.idle_unmute_rearm_volume = None;
                        }
                    }
                }
                if let Some(m) = muted {
                    // Only a complete muted + valid-volume sample is
                    // fresh evidence for a restore retry. A muted-only
                    // ack still runs the bookkeeping below, but must
                    // not let a retry reuse the stale stored volume.
                    if volume.is_some() {
                        self.volume_seq += 1;
                    }
                    if let Some(r)=self.restore.as_mut(){
                        if r.shared_wait.as_ref().is_some_and(|w|!w.matching_volume){r.volume_seq_at_send=self.volume_seq;}
                    }
                    // Captured before ack bookkeeping clears it.
                    let our_unmute = !m
                        && (self.unmute_sent.is_some()
                            || self.restore.as_ref().is_some_and(|r| r.attempts > 0));
                    if our_unmute {
                        // Unmute acknowledgement: latency is confirmed
                        // main content -> ack, not dispatch -> ack.
                        let since = self
                            .restore
                            .as_ref()
                            .map(|r| r.since)
                            .or(self.unmute_sent);
                        if let Some(t) = since {
                            s["ad_restore_ms"] = json!(t.elapsed().as_millis() as u64);
                        }
                        self.unmute_sent = None;
                        self.mute_at = None;
                    }
                    if m && self.owned {
                        if let Some(sent)=self.mute_sent.take(){
                            // A complete response matching our admitted
                            // automatic mute, not transport acceptance or a
                            // muted-only sample, qualifies for reconnect grace.
                            self.recovery_mute_confirmed=self.recovery_mute_admitted
                                && !self.recovery_grace_used
                                && self.restore_until.is_none()
                                && matching_full && volume.is_some_and(|v|v.fract()==0.)
                                && sent.elapsed()<Duration::from_secs(5)
                                && self.recovery_roster_exact
                                && controller.is_some_and(|id|!id.is_empty()&&id.len()<=128)
                                && auto_mute_mode(&s["policy_overrides"])=="aggressive"
                                && s["policy_overrides"]["controller_mode"]=="cooperative"
                                && self.unmute_sent.is_none() && self.restore.is_none()
                                && s["command_pending"]==false;
                            // Attribute only a matching ad episode. A delayed report
                            // or a non-ad Aggressive mute must not overwrite its timing.
                            let origin=self.mute_sent_ad_started.take();
                            let matching_ad=self.in_ad() && origin.is_some() && origin==self.ad_started;
                            s["auto_mute_confirm_scope"]=json!(if matching_ad{"advertisement"}else if origin.is_some(){"prior_ad"}else{"non_ad"});
                            s["auto_mute_confirm_ms"]=json!(sent.elapsed().as_millis() as u64);
                            if !self.in_ad(){self.mute_at=None;}
                            if matching_ad {
                                if let Some(t)=origin{s["ad_mute_ms"]=json!(t.elapsed().as_millis() as u64);}
                                s["ad_mute_reason"]=json!("confirmed");
                            }
                        }
                    }
                    // A volume change after a restore became pending
                    // is manual/shared intervention during the restore
                    // window: cancel and relinquish rather than unmute
                    // over it. (A different volume already present when
                    // the pending restore was created, e.g. reconnect,
                    // is the restore target, not an intervention.)
                    if m
                        && self.restore.as_ref().is_some_and(|r| {
                            volume.is_some_and(|v| v as i64 != r.volume)
                        })
                    {
                        self.clear_owned();
                        self.audio_suppressed = true;
                        self.idle_unmute_rearm_volume = None;
                    }
                    // Aggressive ownership is sample-exact: a volume
                    // change we did not dispatch while we own the mute
                    // is external control; relinquish and suppress
                    // instead of restoring over the user's change.
                    if m
                        && self.owned
                        && auto_mute_mode(&s["policy_overrides"]) == "aggressive"
                        && self.owned_volume.is_some()
                        // Compare only an actual valid volume report, not
                        // the -1 sentinel or a stale cached value on reset.
                        && volume.is_some_and(|v| Some(v as i64) != self.owned_volume)
                    {
                        self.clear_owned();
                        self.audio_suppressed = true;
                        self.idle_unmute_rearm_volume = None;
                    }
                    if !m {
                        // Our own delayed unmute ack landing inside a
                        // back-to-back ad is not manual intervention:
                        // keep ownership so this ad can be muted again.
                        if self.owned && self.in_ad() && s["muted"] == true && !our_unmute {
                            if let Some(a) = &mut self.ad {
                                a.manual = true
                            }
                        }
                        // A delayed pre-mute sample can arrive before the TV acknowledges mute.
                        let restore_acked = self
                            .restore
                            .as_ref()
                            .is_some_and(|r| r.attempts > 0);
                        if our_unmute && self.in_ad() && self.owned {
                            self.unmute_sent = None;
                            self.restore = None;
                        } else if restore_acked
                            || s["muted"] == true
                            || self.mute_at.is_none_or(|t| t.elapsed().as_secs() >= 2)
                        {
                            if self.owned && s["muted"] == true && !restore_acked {
                                // Anonymous receiver unmute is not proven
                                // user intent. Respect it now. Only the
                                // same-volume, acknowledged idle mute in
                                // Aggressive may re-arm at a later ad.
                                self.audio_suppressed = true;
                                self.idle_unmute_rearm_volume =
                                    if !our_unmute
                                        && self.ad.is_none()
                                        && s["playback"].as_i64() == Some(-1)
                                        && auto_mute_mode(&s["policy_overrides"]) == "aggressive"
                                        && self.mute_sent.is_none()
                                        && s["auto_mute_confirm_scope"] == "non_ad"
                                        && self.roster_seen && self.screen_present
                                        && num(&s["controller_count"]) == Some(1.)
                                        && volume.is_some()
                                        && volume == self.owned_volume.map(|v| v as f64)
                                    {
                                        volume.map(|v| v as i64)
                                    } else { None };
                            }
                            self.clear_owned();
                        }
                    }
                    s["muted"] = json!(m);
                    s["mute_known"] = json!(true);
                    if !m && volume.is_some() && !self.owned {
                        if let Some(o)=s.as_object_mut(){o.remove("audio_recovery_status");}
                    }
                    // Ownership may have been cleared by intervention above.
                    if !m {
                        if !self.owned || self.mute_credit_confirmed || our_unmute {
                            self.invalidate_mute_credit();
                        } else {
                            self.mute_credit_at = None;
                        }
                    } else if matching_full && self.owned && !self.audio_suppressed
                        && self.unmute_sent.is_none() && self.restore.is_none()
                    {
                        if credit_ack {
                            self.mute_credit_pending_at = None;
                            self.mute_credit_confirmed = true;
                        }
                        if self.mute_credit_confirmed {
                            self.mute_credit_at = Some(Instant::now());
                            self.credit_muted_ad(&mut s);
                        }
                    } else if volume.is_some() {
                        self.invalidate_mute_credit();
                    }
                    #[cfg(any(test, feature = "handoff-runtime"))]
                    if self.trial_audio_unresolved && m { self.trial_unmuted_serial=None; }
                    #[cfg(any(test, feature = "handoff-runtime"))]
                    if self.trial_audio_unresolved && !m && volume.is_some() && !self.owned &&
                       self.mute_sent.is_none() && self.unmute_sent.is_none() && self.restore.is_none() {
                        // This observation is only provisional until all tasks
                        // join and no later write admission changes the serial.
                        self.trial_unmuted_serial=self.trial_metadata_group.as_ref().and_then(|g|g.write_serial());
                    }
                }
            }
            "onPlaybackSpeedChanged" => self.observe_speed(&mut s,&d["playbackSpeed"],Instant::now()),
            "onVideoQualityChanged" => s["quality"] = d["qualityLevel"].clone(),
            "autoplayUpNext" => {
                s["up_next"]=json!(id);
                let allowed=self.pending_video.is_empty()&&self.ad.is_none()&&super::current_channel::ready(&s);
                self.title.observe_upnext(id,&s,allowed,
                    #[cfg(any(test,feature="handoff-runtime"))] self.trial_metadata_group.as_ref());
            },
            "onAutoplayModeChanged" => s["autoplay"] = d["autoplayMode"].clone(),
            "loungeStatus" => {
                let roster = serde_json::from_str::<Value>(text(&d["devices"]))
                    .unwrap_or_else(|_| d["devices"].clone());
                let Some(roster) = roster.as_array() else {
                    self.recovery_roster_exact=false;
                    self.recovery_mute_confirmed=false;
                    self.recovery_grace_until=None;
                    if let Some(w)=self.restore.as_mut().and_then(|r|r.shared_wait.as_mut()){
                        w.departed=false;w.playing_confirmed=None;w.matching_volume=false;
                    }
                    return;
                };
                let present = roster.iter().any(|x| x["type"] == "LOUNGE_SCREEN");
                // A malformed/unknown roster is not proof that a
                // previously present screen left. Accept an empty full
                // roster, but never infer absence from unrecognized rows.
                if roster.iter().any(|x| x["type"].as_str().is_none_or(str::is_empty))
                    || (!present && roster.iter().any(|x| x["type"] != "REMOTE_CONTROL"))
                {
                    self.recovery_roster_exact=false;
                    self.recovery_mute_confirmed=false;
                    self.recovery_grace_until=None;
                    if let Some(w)=self.restore.as_mut().and_then(|r|r.shared_wait.as_mut()){
                        w.departed=false;w.playing_confirmed=None;w.matching_volume=false;
                    }
                    return;
                }
                self.roster_seen = true;
                self.screen_present = present;
                let own=controller.filter(|id|!id.is_empty()&&id.len()<=128);
                let matches=own.map_or(0,|id|roster.iter().filter(|x|x["type"]=="REMOTE_CONTROL"&&x["id"].as_str()==Some(id)).count());
                let controllers=roster.iter().filter(|x|x["type"]=="REMOTE_CONTROL").map(|x|{
                    let is_self=matches==1&&own.is_some_and(|id|x["id"].as_str()==Some(id));
                    let n=x["name"].as_str().filter(|n|!n.is_empty()&&n.len()<=128&&!n.chars().any(char::is_control)&&own!=Some(*n)&&x["id"].as_str()!=Some(*n));
                    let mut row=json!({"name":n,"self":is_self});
                    // Only a receiver-reported label in a uniquely identified
                    // live session roster; never infer from name or app.
                    if matches==1&&!is_self{
                        let label=x["clientName"].as_str();
                        let kind=label.and_then(|label|{
                            if ["ios","ipados","android"].iter().any(|v|label.eq_ignore_ascii_case(v)){Some("mobile")}
                            else if ["macos","windows","linux","desktop"].iter().any(|v|label.eq_ignore_ascii_case(v)){Some("desktop")}
                            else if label.eq_ignore_ascii_case("web"){Some("web")}
                            else{None}
                        }).or_else(||{
                            // A web app indicates a reported web client only,
                            // not a desktop OS. Malformed clientName must not
                            // be repaired by another field.
                            let safe_label=x.get("clientName").is_none()||label.is_some_and(|v|!v.is_empty()&&v.len()<=40&&v.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b)));
                            if safe_label&&x["app"].as_str().is_some_and(|v|v.eq_ignore_ascii_case("web")){Some("web")}else{None}
                        });
                        if let Some(kind)=kind{row["client_kind"]=json!(kind);}
                    }
                    row
                }).collect::<Vec<_>>();
                self.recovery_roster_exact=roster.iter().filter(|x|x["type"]=="LOUNGE_SCREEN").count()==1
                    && roster.iter().all(|x|matches!(x["type"].as_str(),Some("LOUNGE_SCREEN"|"REMOTE_CONTROL")))
                    && controllers.len()==1 && matches==1;
                if !self.recovery_roster_exact {
                    self.recovery_mute_confirmed=false;
                    self.recovery_grace_until=None;
                }
                if !present || controllers.len() != 1 {
                    self.idle_unmute_rearm_volume = None;
                }
                let own_present=roster.iter().filter(|x|x["type"]=="LOUNGE_SCREEN").count()==1&&
                    roster.iter().all(|x|matches!(x["type"].as_str(),Some("LOUNGE_SCREEN"|"REMOTE_CONTROL")))&&matches==1;
                self.observe_shared_restore_roster(&s,controllers.len(),own_present,self.recovery_roster_exact);
                s["controller_count"] = json!(controllers.len());
                s["controllers"] = json!(controllers);
            }
            "playlistModified" | "onPlaylistModified" | "nowPlayingPlaylist" => {
                // A playlist refresh for the video already playing is
                // not navigation in flight. Keeping it pending would
                // block Aggressive audio indefinitely.
                if video(id) && s["video_id"] == id {
                    self.pending_video.clear();
                    self.nav = json!({});
                } else {
                    if video(id)&&self.pending_video!=id{
                        // A different pending video invalidates the old
                        // channel/video quick-add context immediately, not
                        // only once the new playback frame arrives.
                        super::current_channel::invalidate(&mut s);
                    }
                    self.pending_video = id.into();
                    self.clear_buffer(&mut s);self.buffer_nonce_ready=false;
                    self.clear_early_identity();self.cancel_shared_restore_wait();self.title.cancel_ad_content();if let Some(a)=self.ad.as_mut(){a.content_hint=None;}
                    self.title.cancel_next(Some(id));
                    self.invalidate_speed_anchor_in(&mut s);
                    self.nav = d.clone();
                }
                s["queue_complete"] = json!(false);
                s["queue"] = Value::Null;
            }
            _ => {}
        }
        if matches!(name, "hasPreviousNextChanged" | "onHasPreviousNextChanged")
            && video(id)
            && s["video_id"] != id
        {
            if self.pending_video!=id{super::current_channel::invalidate(&mut s);}
            self.pending_video = id.into();
            self.clear_buffer(&mut s);self.buffer_nonce_ready=false;
            self.clear_early_identity();self.cancel_shared_restore_wait();self.title.cancel_ad_content();if let Some(a)=self.ad.as_mut(){a.content_hint=None;}
            self.title.cancel_next(Some(id));
            self.invalidate_speed_anchor_in(&mut s);
            self.nav = d.clone();
        }
        if let Some(list) = queue_list(&d["videoIds"]) {
            s["queue"] = json!(list);
            s["queue_complete"] = json!(true);
            let current = text(&s["video_id"]);
            if list.iter().filter(|x| **x == current).count() == 1 {
                let pos = list.iter().position(|x| *x == current).unwrap();
                s["has_next"] = json!(pos + 1 < list.len());
                s["has_previous"] = json!(pos > 0);
            }
        } else if !d["videoIds"].is_null() {
            // A malformed replacement cannot remain authoritative.
            s["queue"] = Value::Null;
            s["queue_complete"] = json!(false);
        }
        for (key, field) in [("hasNext", "has_next"), ("hasPrevious", "has_previous")] {
            if let Some(b) = flag(&d[key]) {
                if !self.pending_video.is_empty() && s["video_id"] != self.pending_video {
                    self.nav[key] = json!(b)
                } else {
                    s[field] = json!(b)
                }
            }
        }
        self.publish_settings_audio_busy(&mut s);
    }
    fn set_ad_mute_reason(s: &mut Value, a: &mut Ad, reason: &'static str) {
        if a.block_reason != reason {
            if !matches!(reason, "eligible" | "dispatched" | "confirmed") {
                s["ad_mute_blocked_count"] =
                    json!(s["ad_mute_blocked_count"].as_u64().unwrap_or(0) + 1);
            }
            a.block_reason = reason;
        }
        s["ad_mute_reason"] = json!(reason);
    }
    pub(super) fn observe_auto_queued(&mut self,cmd:&str,muted:Option<bool>){
        if cmd=="setVolume" && muted==Some(true) && self.owned && self.mute_sent.is_some(){
            self.recovery_mute_admitted=true;
        }
        if self.journal.queued(cmd,muted,self.selected_reason.take()){self.journal.publish(&mut self.state.lock().unwrap());}
    }
    pub(super) fn observe_auto_transport(&mut self,volume:bool,ok:bool){if self.journal.transport(volume,ok){self.journal.publish(&mut self.state.lock().unwrap());}}
    pub fn auto_seek_transport(&mut self,ok:bool){
        let state=self.state.clone();let s=state.lock().unwrap();
        self.undo.auto_transport(super::segment_undo::Epoch(self.lookup_generation),text(&s["video_id"]),ok,super::segment_undo::now_ms());
        if !ok{self.seek_measure_at=None;}
    }
    pub fn undo_return_transport(&mut self,ok:bool){self.undo.undo_transport(ok);}
    pub fn auto_command_failed(&mut self, cmd: &str) {
        if cmd=="auto" {
            self.undo.invalidate();
            self.seek_measure_at=None;
            if let Some(a)=self.ad.as_mut(){a.skip_measure_at=None;}
            return;
        }
        if cmd != "setVolume" {
            return;
        }
        self.recovery_mute_admitted=false;
        self.recovery_mute_confirmed=false;
        self.recovery_grace_until=None;
        self.mute_sent = None;self.mute_sent_ad_started=None;
        self.invalidate_mute_credit();
        self.last_mute_at = None;
        let state = self.state.clone();
        let mut s = state.lock().unwrap();
        if let Some(a) = &mut self.ad {
            Self::set_ad_mute_reason(&mut s, a, "transport_failed");
        }
    }
    pub fn manual(&mut self, mut r: Value) -> Option<(String, Value)> {
        drop(self.control_write_ticket.take());
        let state = self.state.clone();
        let mut s = state.lock().unwrap();
        // A stale queued request from an earlier connection must not execute
        // as (or clear the pending flag of) a newly accepted device command.
        let action=r["action"].as_str().and_then(rustwrt_cast_core::survey_diag::manual_action);
        if (r.get("_command_ticket").is_some() || s.get("_command_ticket").is_some())
            && r["_command_ticket"] != s["_command_ticket"] {
                drop(s);self.debug_manual(action,"not_dispatched",Some("stale_request"),None);return None;
            }
        // Once a matching admitted command reaches this worker, revoke
        // the display proof even if dispatch subsequently fails.
        self.clear_buffer(&mut s);self.buffer_nonce_ready=false;
        if matches!(text(&r["action"]),"next"|"previous"|"play_video"|"dpad"){
            self.clear_early_identity();self.cancel_shared_restore_wait();self.title.cancel_ad_content();if let Some(a)=self.ad.as_mut(){a.content_hint=None;}
        }
        let mut failure="state_changed";
        if s["command_pending"] == true
            && s["connection"] == "connected"
            && s["policy_overrides"]["controller_mode"] != "passive"
        {
            let mut prepared=command(&s,&r);
            // An index accepted before duration reprojection must not
            // silently select some other segment at dispatch.
            if r["action"]=="skip_segment"&&r.get("_command_ticket").is_some()
                && prepared.as_ref().is_ok_and(|cmd|r["_segment_target"]!=json!([s["video_id"],cmd.1["newTime"]]))
            {prepared=Err("segment changed".into());}
            if prepared.is_ok() {
                if r["action"]=="undo_segment"{
                    let valid=self.undo.take(super::segment_undo::Epoch(self.lookup_generation),text(&s["video_id"]),num(&s["position"]).unwrap_or(-1.),super::segment_undo::now_ms(),self.sample.elapsed()<Duration::from_secs(5)&&self.ad.is_none()&&s["ad_active"]==false&&self.undo_policy_epoch==s["_segment_policy_epoch"].as_u64().unwrap_or(0),num(&s["seek_start"]).unwrap_or(0.),num(&s["seek_end"]).unwrap_or(0.));
                    prepared=valid.map(|dest|("seekTo".into(),json!({"newTime":dest}))).ok_or_else(||"undo unavailable".into());
                }else{
                    // Explicit manual control invalidates any old offer or
                    // bypass; never reinterpret another manual seek as undo.
                    self.undo.invalidate();
                }
                s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
            }
            if let Ok(cmd) = prepared {
                // A validated manual dispatch may complete before the next
                // automatic selector observes any pending flag. Veto only
                // reconnect grace here; ordinary non-audio manual commands
                // retain their existing ownership/transport behavior.
                self.veto_reconnect_grace();
                if matches!(r["action"].as_str(), Some("mute" | "volume")) {
                    self.clear_owned();
                    self.audio_suppressed = true;
                    self.idle_unmute_rearm_volume = None;
                    if let Some(a) = &mut self.ad {
                        a.manual = true
                    }
                }
                if r["action"] == "skip_ad" {
                    if let Some(a) = &mut self.ad {
                        a.attempts = a.attempts.saturating_add(1);
                        a.at = Instant::now();
                        a.skip_sent_at = Some(Instant::now());
                        a.skip_measure_at=a.skip_sent_at;s["ad_skip_confirm_ms"]=Value::Null;
                        s["ad_skip_pending"] = json!(true)
                    }
                }
                if cmd.0 == "seekTo" {
                    self.cancel_shared_restore_wait();
                    self.seek = None; self.seek_measure_at=None;
                }
                self.command_measure_valid=true;
                s["command_confirm_ms"]=Value::Null;
                if cmd.0=="seekTo"{s["seek_confirm_ms"]=Value::Null;}
                if matches!(text(&r["action"]), "queue_add"|"queue_next"|"queue_remove"|"queue_move") {
                    // Local snapshot at dispatch, never caller-supplied.
                    r["_queue_before"]=json!(cached_queue(&s));
                }
                self.pending = Some((r, cmd.1.clone(), s["video_id"].clone(), Instant::now()));
                self.publish_settings_audio_busy(&mut s);
                self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
                drop(s);self.debug_manual(action,"dispatch_ready",None,None);
                return Some(cmd);
            }
            failure="dispatch_validation";
        }
        s["command_pending"] = json!(false);
        s["command_status"] = json!("failed");
        drop(s);self.debug_manual(action,"not_dispatched",Some(failure),None);
        None
    }
    pub fn delivered(&mut self, ok: bool) {
        // A playback event can confirm a command before the HTTP response arrives.
        if self.pending.is_none() {
            return;
        }
        if ok
            && self
                .pending
                .as_ref()
                .is_some_and(|(r, _, _, _)| r["action"] != "dpad")
        {
            return;
        }
        if !ok && self.pending.as_ref().is_some_and(|(r,_,_,_)|r["action"]=="skip_ad"){
            if let Some(a)=self.ad.as_mut(){a.skip_measure_at=None;}
        }
        self.command_measure_valid=false;
        let (action,elapsed)=self.pending.take().map(|(r,_,_,at)|(r["action"].as_str().and_then(rustwrt_cast_core::survey_diag::manual_action),at.elapsed().as_millis().min(u64::MAX as u128) as u64)).unwrap_or((None,0));
        let mut s = self.state.lock().unwrap();
        s["command_pending"] = json!(false);
        s["command_status"] = json!(if ok { "delivered" } else { "failed" });
        drop(s);self.debug_manual(action,if ok{"transport_delivered"}else{"transport_failed"},Some(if ok{"transport_only"}else{"transport_error"}),Some(elapsed));
    }
    fn confirm(&mut self, name: &str, d: &Value) {
        let Some((r, args, before, at)) = &self.pending else {
            return;
        };
        let mut s = self.state.lock().unwrap();
        let t = text(&r["text"]);
        let playback = matches!(name, "nowPlaying" | "onStateChange") && self.ad.is_none();
        // Reuse the same monotonic instant and exact return window for the
        // positive test and for arming the segment bypass below.
        let undo_now=super::segment_undo::now_ms();
        let mut confirmed = match text(&r["action"]) {
            "next" | "previous" => {
                playback && video(text(&d["videoId"])) && d["videoId"] != *before
            }
            "play_video" => playback && d["videoId"] == t,
            "pause" => playback && num(&d["state"]) == Some(2.),
            "play" => playback && num(&d["state"]) == Some(1.),
            "volume" => name == "onVolumeChanged" && num(&d["volume"]) == num(&args["volume"]),
            "mute" => name == "onVolumeChanged" && flag(&d["muted"]) == flag(&args["muted"]),
            "skip_ad" => {
                name == "onAdStateChange" && num(&d["adState"]) == Some(1082.)
                    || num(&d["state"]) == Some(1082.)
            }
            "undo_segment" => {
                playback && d["videoId"]==*before && s["video_id"]==*before &&
                    num(&d["currentTime"]).is_some_and(|v|self.undo.return_matches(
                        super::segment_undo::Epoch(self.lookup_generation),text(before),v,undo_now))
            }
            "seek" | "back10" | "forward10" | "skip_segment" => {
                playback
                    && s["video_id"] == *before
                    && num(&d["currentTime"]).is_some_and(|v| {
                        (v - num(&args["newTime"]).unwrap_or(-100.)).abs()
                            <= 1.5 + at.elapsed().as_secs_f64()
                    })
            }
            "queue_add" | "queue_next" | "queue_remove" | "queue_move"
                if s["queue_complete"] == true && s["video_id"] == *before =>
            {
                queue_list(&d["videoIds"]).is_some_and(|q| {
                    // Never confirm from a stale cached list, malformed
                    // frame, or unknown dispatch baseline.
                    if s["queue"] != json!(q) { return false; }
                    let Some(mut expected)=queue_list(&r["_queue_before"]) else {return false;};
                    match text(&r["action"]) {
                        "queue_remove" => {
                            expected.retain(|id|*id!=t);
                            expected==q
                        }
                        "queue_add" => {
                            expected.push(t);
                            expected==q
                        }
                        "queue_next" => {
                            let Some(cur)=expected.iter().position(|id|Some(*id)==before.as_str()) else{return false;};
                            if expected.iter().filter(|id|Some(**id)==before.as_str()).count()!=1 {return false;}
                            expected.insert(cur+1,t);
                            expected==q
                        }
                        _ => args["videoIds"] == q.join(","),
                    }
                })
            }
            _ => false,
        };
        if confirmed || at.elapsed().as_secs() >= 7 {
            let action=r["action"].as_str().and_then(rustwrt_cast_core::survey_diag::manual_action);
            let elapsed=at.elapsed();let mut verified=confirmed&&self.command_measure_valid&&elapsed<Duration::from_secs(7);
            if r["action"]=="undo_segment"{
                if verified{
                    // `confirmed` above used return_matches with these exact
                    // arguments and this same instant. Do not publish a
                    // successful return if bypass landing cannot be armed.
                    if !self.undo.confirm_return(super::segment_undo::Epoch(self.lookup_generation),text(before),num(&d["currentTime"]).unwrap_or(-1.),undo_now){
                        confirmed=false;verified=false;
                    }
                }else{
                    // A matching position after timeout/reader invalidation
                    // cannot complete an Undo whose protection was discarded.
                    self.undo.undo_transport_failed();confirmed=false;
                }
            }
            if verified{
                let ms=elapsed.as_millis() as u64;s["command_confirm_ms"]=json!(ms);
                if matches!(text(&r["action"]),"seek"|"back10"|"forward10"|"skip_segment"){s["seek_confirm_ms"]=json!(ms);}
            }
            self.command_measure_valid=false;
            s["command_status"] = json!(if confirmed { "sent" } else { "unconfirmed" });
            s["command_pending"] = json!(false);
            self.pending = None;
            drop(s);
            let (phase,reason)=if verified{("receiver_confirmed",None)}else if confirmed{("confirmation_unverified",Some(if elapsed>=Duration::from_secs(7){"confirmation_timeout"}else{"reader_changed"}))}else{("confirmation_timeout",Some("confirmation_timeout"))};
            self.debug_manual(action,phase,reason,Some(elapsed.as_millis().min(u64::MAX as u128) as u64));
        }
    }
    #[cfg(test)]
    pub fn tick(&mut self) -> Option<(String, Value)> {
        self.select_action(false)
    }
    fn ad_snapshot(s: &mut Value, a: &Ad) {
        let raw = a.pos + a.sample_at.elapsed().as_secs_f64();
        let pos = if a.duration > 0. {
            raw.min(a.duration)
        } else {
            raw
        };
        let estimate = s["ad_skippable"] == true
            && s["ad_can_skip"] != true
            && pos < 5.
            && (a.duration <= 0. || a.duration > 5.);
        s["ad_skip_estimated"] = json!(estimate);
        s["ad_skip_in"] = json!(estimate.then(|| (5. - pos).ceil() as u64));
        s["ad_skip_at"] = json!(estimate.then_some(5));
        s["ad_position"] = json!(pos.max(0.));
        s["ad_duration"] = json!(a.duration);
    }
    pub fn refresh_ad(&self) {
        if let Some(a) = &self.ad {
            Self::ad_snapshot(&mut self.state.lock().unwrap(), a);
        }
    }
    fn observe_segment_duration(&mut self,s:&mut Value,duration:f64){
        if !duration.is_finite()||duration<=0.||self.segment_duration==Some(duration){return;}
        let old=self.segment_duration.replace(duration);
        let Some((rows,minimum,epoch))=self.segment_source.as_ref()else{return;};
        if *epoch!=s["_segment_policy_epoch"].as_u64().unwrap_or(0)||self.lookup_key!=self.lookup_diag_key{
            self.segment_source=None;return;
        }
        if !segment_modes::duration_filter_changed(rows,old,duration){return;}
        let list=segment_modes::merge_source(rows,*minimum,Some(duration));
        if list!=s["segments"]{
            // A removed or changed interval cannot leave an old undo
            // offer/bypass active. Already dispatched seek accounting
            // remains with its independent transport/receiver proof.
            self.undo.invalidate();s["undo_segment_available"]=json!(false);
            if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
            s["segment_fetch_status"]=json!(if list.as_array().is_some_and(|a|a.is_empty()){"empty"}else{"ready"});
            s["segments"]=list;
        }
    }
    fn refresh_display_title(&mut self,id:&str,s:&mut Value){
        if self.pending_video.is_empty(){
            self.title.tick(id,s,
                #[cfg(any(test,feature="handoff-runtime"))] self.trial_metadata_group.as_ref());
        }
    }
    fn invalidate_speed_anchor(&mut self){
        if self.speed_anchor.take().is_some(){self.speed_projection_invalid=true;}
    }
    fn invalidate_speed_anchor_in(&mut self,s:&mut Value){
        self.invalidate_speed_anchor();
        if self.speed_projection_invalid{
            self.clear_buffer(s);self.buffer_nonce_ready=false;
            if s["position_known"]==true{super::current_channel::invalidate(s);}
            s["position_known"]=json!(false);
        }
    }
    fn projected_position(&self,s:&Value,now:Instant)->Option<f64>{
        if self.speed_projection_invalid{return None;}
        if s["playback"]!=1||now.saturating_duration_since(self.sample)>=Duration::from_secs(15){return self.pos.is_finite().then_some(self.pos);}
        let (at,base)=self.speed_anchor.unwrap_or((self.sample,self.pos));
        let rate=num(&s["speed"]).filter(|v|*v>0.).unwrap_or(1.);
        let projected=base+now.saturating_duration_since(at).as_secs_f64()*rate;
        if !projected.is_finite(){return None;}
        // Preserve baseline projection for ordinary receiver samples. Clamp
        // only a locally rebased projection to a consistent known duration.
        if self.speed_anchor.is_some(){
            if let Some(duration)=num(&s["duration"]).filter(|d|*d>0.&&base<=*d){return Some(projected.min(duration));}
        }
        Some(projected)
    }
    fn speed_projection_safe(&self,s:&Value,now:Instant)->bool{
        s["connection"]=="connected"&&s["playback"]==1&&s["position_known"]==true
            &&now.saturating_duration_since(self.sample)<Duration::from_secs(15)
            &&self.ad.is_none()&&s["ad_active"]==false&&self.pending_video.is_empty()
            &&self.pending.is_none()&&s["command_pending"]!=true&&self.seek.is_none()&&!self.seek_write_pending()
    }
    fn observe_speed(&mut self,s:&mut Value,value:&Value,now:Instant){
        let Some(new)=num(value).filter(|v|*v>0.)else{return;};
        let old=num(&s["speed"]).filter(|v|*v>0.).unwrap_or(1.);
        if new==old{return;}
        let boundary=if self.speed_projection_safe(s,now){self.projected_position(s,now)}else{None};
        if let Some(at)=boundary{
            self.speed_anchor=Some((now,at));
        }else{
            self.speed_anchor=None;self.speed_projection_invalid=true;
            if s["position_known"]==true{super::current_channel::invalidate(s);}
            s["position_known"]=json!(false);
            self.clear_buffer(s);self.buffer_nonce_ready=false;
        }
        s["speed"]=json!(new);
    }
    pub fn select_action(&mut self, urgent_only: bool) -> Option<(String, Value)> {
        use super::observability::Reason;
        self.selected_reason=None;
        // A previous selection that was never handed out cannot execute.
        // A handed-out ticket is not here and remains owned by its Post.
        drop(self.autoplay_ticket.take());drop(self.seek_write_ticket.take());drop(self.control_write_ticket.take());
        self.expire_restore();
        if self.pending.is_some() {
            self.confirm("", &Value::Null)
        }

        self.refresh_statistics();
        let state = self.state.clone();
        let mut s = state.lock().unwrap();
        self.publish_settings_audio_busy(&mut s);
        // With grace armed, any conflicting local command, policy change,
        // or known ambiguous roster cancels it without renewing ownership.
        // Before the original deadline existing behavior is unchanged.
        // A restore already admitted in grace uses its ordinary bounded
        // retry machinery (its in-flight writer is not a NEW command).
        if self.recovery_grace_until.is_some() {
            let existing_grace_restore=self.restore.as_ref().is_some_and(|r|r.attempts>0);
            let otherwise_safe=auto_mute_mode(&s["policy_overrides"])=="aggressive"
                && s["policy_overrides"]["controller_mode"]=="cooperative"
                && s["command_pending"]==false && s["ad_skip_pending"]==false
                && s["auto_seek_pending"]==false
                && self.pending.is_none() && self.pending_video.is_empty()
                && !self.autoplay_pending() && !self.seek_write_pending()
                && (!self.roster_seen || self.recovery_roster_exact);
            if !otherwise_safe || (!existing_grace_restore && !self.reconnect_grace_policy_safe(&mut s)) {
                self.recovery_grace_until=None;
                if self.restore_until.is_some_and(|until|Instant::now()>=until){
                    self.clear_owned();
                    s["audio_recovery_status"]=json!("unresolved_after_reconnect");
                    self.publish_settings_audio_busy(&mut s);
                }
            }
        }
        let grace_only=self.grace_after_original();
        let snoozed=crate::snooze::active(&mut s);
        let policy_epoch=s["_segment_policy_epoch"].as_u64().unwrap_or(0);
        if self.undo_policy_epoch!=policy_epoch{self.undo.invalidate();self.undo_policy_epoch=policy_epoch;s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}}
        if s["connection"] != "connected" {
            return None;
        }
        let p = &s["policy_overrides"];
        let skip_ads = !snoozed && p["skip_ads"] == "1";
        let mode = auto_mute_mode(p);
        if self.mode_seen != mode {
            // An explicit mode change ends manual suppression; an
            // in-flight owned mute is never transferred silently.
            if !self.mode_seen.is_empty() {
                self.audio_suppressed = false;
                self.idle_unmute_rearm_volume = None;
                self.aggressive_attempts = 0;
                // Policy change cancels a pending restore episode and
                // re-arms bounded attempts under the new policy.
                self.restore = None;
                self.restore_attempts_total = 0;
            }
            self.mode_seen = mode;
        }
        if self.early_identity.as_ref().is_some_and(|(_,until)|Instant::now()>=*until){self.clear_early_identity();}
        let main = self.main_playing(&s);
        let early_main = self.early_main(&s);
        if main && !self.was_main {
            self.audio_suppressed = false;
            self.idle_unmute_rearm_volume = None;
            self.aggressive_attempts = 0;
            if self.restore.is_none() {
                self.restore_attempts_total = 0;
            }
        }
        self.was_main = main;
        let p_audio = p["controller_mode"] != "passive";
        let enabled = !snoozed && p_audio && s["command_pending"] != true;
        let shared =
            p["controller_mode"] == "cooperative" && num(&s["controller_count"]).unwrap_or(0.) > 1.;
        let now=Instant::now();
        let fresh = now.saturating_duration_since(self.sample)<Duration::from_secs(15);
        if !fresh {
            if s["position_known"]==true{super::current_channel::invalidate(&mut s);}
            s["position_known"] = json!(false);
            self.invalidate_speed_anchor_in(&mut s);
        }
        if self.speed_anchor.is_some()&&!self.speed_projection_safe(&s,now){self.invalidate_speed_anchor_in(&mut s);}
        let pos=match self.projected_position(&s,now){
            Some(pos)=>pos,
            None=>{
                self.speed_projection_invalid=true;self.speed_anchor=None;
                if s["position_known"]==true{super::current_channel::invalidate(&mut s);}
                s["position_known"]=json!(false);
                self.pos
            }
        };
        if s["position_known"] == true {
            s["position"] = json!(pos)
        }
        self.expire_buffer(&mut s,now,pos);
        let undo_target=self.undo.target(super::segment_undo::Epoch(self.lookup_generation),text(&s["video_id"]),pos,super::segment_undo::now_ms(),self.sample.elapsed()<Duration::from_secs(5)&&self.ad.is_none()&&s["ad_active"]==false&&s["position_known"]==true);
        s["undo_segment_available"]=json!(undo_target.is_some());
        if let Some(target)=undo_target{s["_undo_segment_target"]=json!(target);}else if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
        if self
            .seek
            .is_some_and(|(_, _, t)| t.elapsed().as_secs() >= 5)
        {
            self.seek = None; self.seek_measure_at=None;
        }
        self.publish_seek_busy(&mut s);
        // A navigation acknowledgement may arrive after a short pre-roll.
        // Never compete with manual volume or mute actions.
        let audio_allowed = p_audio
            && (s["command_pending"] != true
                || matches!(
                    text(&s["command_action"]),
                    "previous" | "next" | "play_video"
                ));
        let can_mute = !grace_only && !snoozed && audio_allowed
            && !shared
            && s["mute_known"] == true
            && num(&s["volume"]).is_some_and(|v| (0. ..=100.).contains(&v))
            && self.last_mute_at.is_none_or(|t| {
                t.elapsed().as_millis() >= if self.in_ad() { 850 } else { 750 }
            });
        // Aggressive is stricter than Normal: confirmed roster with the
        // screen present, exactly one controller, no navigation in
        // flight, and fresh playback + audio evidence. Anonymous
        // onVolumeChanged matching our dispatch is inferred ownership,
        // never authenticated attribution.
        let receiver_audio_fresh = self.roster_seen
            && self.screen_present
            && num(&s["controller_count"]) == Some(1.)
            && self.pending.is_none()
            && self.playback_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15))
            && self.volume_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        let receiver_audio_ready = receiver_audio_fresh && self.pending_video.is_empty();
        let aggressive_ok = mode == "aggressive" && receiver_audio_ready;
        let early_ready = early_main && receiver_audio_ready;
        if let Some(a) = &mut self.ad {
            Self::ad_snapshot(&mut s, a);
            s["ad_volume_age_ms"] = json!(self.volume_at.map(|t| t.elapsed().as_millis() as u64));
            s["ad_playback_age_ms"] =
                json!(self.playback_at.map(|t| t.elapsed().as_millis() as u64));
            // A TV-origin playlist event can precede a non-skippable
            // preroll, while the main video's navigation acknowledgement
            // cannot arrive until the ad ends. Allow MUTE ONLY in this
            // narrow confirmed-ad case. Do not clear pending navigation,
            // relax non-ad muting/early restoration, or compete with a
            // local command, even a local navigation command.
            let preroll_mute_ready = receiver_audio_fresh
                && video(&self.pending_video)
                && s["command_pending"] != true
                && s["ad_active"] == true
                && s["playback"] == 1081
                && a.mute_ad_observed
                && a.positive_ad_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15));
            let aggressive_ad_ok = aggressive_ok || (mode == "aggressive" && preroll_mute_ready);
            let ready = a.attempts == 0 || a.at.elapsed().as_millis() >= 1500;
            if ready {
                s["ad_skip_pending"] = json!(false)
            }
            // Respect menu unmute until verified ad evidence. Re-arm
            // only the narrow idle-origin case; all hard/manual
            // suppression and existing freshness/roster gates remain.
            if self.audio_suppressed && !a.manual && a.mute_ad_observed
                && aggressive_ad_ok && can_mute && s["muted"] == false
                && self.idle_unmute_rearm_volume.is_some()
                && self.idle_unmute_rearm_volume
                    == num(&s["volume"]).map(|v| v as i64)
            {
                self.audio_suppressed = false;
                self.idle_unmute_rearm_volume = None;
            }
            // Privacy-safe reason for the latest ad-mute decision.
            // This distinguishes a legitimate guard from skip/queue
            // starvation and transport failure in a live snapshot.
            let block_reason = if s["muted"] == true {
                if self.owned { "confirmed" } else { "pre_muted" }
            } else if snoozed {
                "snoozed"
            } else if mode == "off" {
                "mode_off"
            } else if !p_audio {
                "passive"
            } else if shared {
                "shared_controller"
            } else if a.manual {
                "manual"
            } else if self.audio_suppressed {
                "suppressed"
            } else if s["mute_known"] != true
                || !num(&s["volume"]).is_some_and(|v| (0. ..=100.).contains(&v))
            {
                "unknown_volume"
            } else if mode == "aggressive"
                && self.volume_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
            {
                "stale_volume"
            } else if mode == "aggressive" && !self.roster_seen {
                "roster_missing"
            } else if mode == "aggressive" && !self.screen_present {
                "screen_missing"
            } else if mode == "aggressive" && num(&s["controller_count"]) != Some(1.) {
                "controller_count"
            } else if mode == "aggressive" && !self.pending_video.is_empty() && !preroll_mute_ready {
                "navigation_pending"
            } else if mode == "aggressive" && self.pending.is_some() {
                "command_pending"
            } else if mode == "aggressive"
                && self.playback_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
            {
                "stale_playback"
            } else if !audio_allowed {
                "command_pending"
            } else if self.last_mute_at.is_some_and(|t| t.elapsed().as_millis() < 850) {
                "throttle"
            } else if s["ad_mute_attempts"].as_u64().unwrap_or(0) >= 3 {
                "attempts_exhausted"
            } else {
                "eligible"
            };
            let mute_eligible = block_reason == "eligible"
                && can_mute
                && (mode == "normal" || aggressive_ad_ok)
                && s["muted"] == false;
            if mute_eligible && s["ad_mute_eligible_ms"].is_null() {
                s["ad_mute_eligible_ms"] =
                    json!(self.ad_started.map(|t| t.elapsed().as_millis() as u64));
            }
            let skip_ready =
                audio_allowed && skip_ads && s["ad_can_skip"] == true && ready && a.attempts < 3;
            let skip_grace = a.attempts > 0
                && a.skip_sent_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(550));
            // First skip gets a short grace so an immediately skipped
            // ad is not muted needlessly. After that, an eligible mute
            // outranks skip retries: a delayed/non-skippable ad must
            // not starve audio control behind skipAd.
            if skip_ready && (a.attempts == 0 || !mute_eligible) {
                a.attempts += 1;
                a.at = Instant::now();
                a.skip_sent_at = Some(Instant::now());
                        a.skip_measure_at=a.skip_sent_at;s["ad_skip_confirm_ms"]=Value::Null;
                if s["ad_skip_dispatch_ms"].is_null() {
                    s["ad_skip_dispatch_ms"] =
                        json!(self.ad_started.map(|t| t.elapsed().as_millis() as u64));
                }
                s["ad_skip_pending"] = json!(true);
                Self::set_ad_mute_reason(
                    &mut s,
                    a,
                    if mute_eligible { "skip_pending" } else { block_reason },
                );
                self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
                self.selected_reason=Some(Reason::AdSkippable);
                return Some(("skipAd".into(), json!({})));
            }
            if mute_eligible && skip_grace {
                Self::set_ad_mute_reason(&mut s, a, "skip_pending");
                return None;
            }
            if mute_eligible {
                self.owned = true;
                // The exception can acquire an owned mute earlier than
                // ordinary navigation policy. Its restore must not use
                // a stale previous-video Playing report; retain on retry.
                self.preroll_owned |= mode == "aggressive" && !aggressive_ok && preroll_mute_ready;
                #[cfg(any(test, feature = "handoff-runtime"))]
                if self.trial_metadata_group.is_some(){self.trial_audio_unresolved=true;self.trial_unmuted_serial=None;}
                self.owned_volume = num(&s["volume"]).map(|v| v as i64);
                if s["ad_dispatch_ms"].is_null() {
                    s["ad_dispatch_ms"] =
                        json!(self.ad_started.map(|t| t.elapsed().as_millis() as u64));
                }
                s["ad_mute_attempts"] = json!(s["ad_mute_attempts"].as_u64().unwrap_or(0) + 1);
                Self::set_ad_mute_reason(&mut s, a, "dispatched");
                self.invalidate_mute_credit();
                self.mute_credit_pending_at = Some(Instant::now());
                self.mute_sent = Some(Instant::now());
                self.mute_sent_ad_started=self.ad_started;
                self.unmute_sent = None;
                self.restore = None;
                self.restore_attempts_total = 0;
                self.restore_until = None;
                self.recovery_volume_matching=false;
                self.recovery_mute_admitted=false;
                self.recovery_mute_confirmed=false;
                self.recovery_grace_used=false;
                self.recovery_grace_until=None;
                if let Some(o)=s.as_object_mut(){o.remove("audio_recovery_status");}
                self.mute_at = Some(Instant::now());
                self.last_mute_at = Some(Instant::now());
                self.publish_settings_audio_busy(&mut s);
                self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
                self.selected_reason=Some(Reason::Advertisement);
                return Some((
                    "setVolume".into(),
                    json!({"volume":s["volume"],"muted":true}),
                ));
            }
            Self::set_ad_mute_reason(&mut s, a, block_reason);
            // Existing tick, never a network request. All control selection
            // above retains priority; consume only a bounded completed reply.
            let positive=a.positive_ad_at.is_some_and(|t|t.elapsed()<Duration::from_secs(15))&&
                a.content_hint.as_ref().is_some_and(|id|self.pending_video.is_empty()||self.pending_video==*id)&&
                self.pending.is_none()&&s["command_pending"]==false;
            self.title.poll_ad_content(&s,a.epoch_started,positive);
            return None;
        }
        // Aggressive: mute confirmed non-main playback (idle, paused,
        // buffering, ended) too, not only ads. A pre-muted TV is never
        // acquired: muted must be known false from a fresh sample.
        if can_mute
            && aggressive_ok
            && !self.owned
            && !self.audio_suppressed
            && s["muted"] == false
            && !main && !early_main
            && matches!(s["playback"].as_i64(), Some(-1 | 0 | 2 | 3 | 4 | 5))
            && self.aggressive_attempts < 3
        {
            self.aggressive_attempts += 1;
            self.owned = true;
            self.preroll_owned = false;
            #[cfg(any(test, feature = "handoff-runtime"))]
            if self.trial_metadata_group.is_some(){self.trial_audio_unresolved=true;self.trial_unmuted_serial=None;}
            self.owned_volume = num(&s["volume"]).map(|v| v as i64);
            self.invalidate_mute_credit();
            self.mute_credit_pending_at = Some(Instant::now());
            self.mute_sent = Some(Instant::now());
            self.mute_sent_ad_started=None;
            self.unmute_sent = None;
            self.restore = None;
            self.restore_attempts_total = 0;
            self.restore_until = None;
            self.recovery_volume_matching=false;
            self.recovery_mute_admitted=false;
            self.recovery_mute_confirmed=false;
            self.recovery_grace_used=false;
            self.recovery_grace_until=None;
            if let Some(o)=s.as_object_mut(){o.remove("audio_recovery_status");}
            self.mute_at = Some(Instant::now());
            self.last_mute_at = Some(Instant::now());
            self.publish_settings_audio_busy(&mut s);
            self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
            self.selected_reason=Some(Reason::AggressiveNonMain);
            return Some((
                "setVolume".into(),
                json!({"volume":s["volume"],"muted":true}),
            ));
        }
        // Restore only audio we own, via the explicit pending-restore
        // episode: Aggressive waits for confirmed main Playing with a
        // sole controller; Normal keeps legacy playing/paused restore
        // on actual content evidence; Off hands audio back outside an
        // ad. Passive still cancels; cooperative roster presence can
        // suspend an existing episode without dropping its manual override
        // detection or retry budget.
        let shared_wait=self.restore.as_ref().and_then(|r|r.shared_wait.as_ref());
        let invalid_wait=shared_wait.is_some_and(|w|w.since.elapsed()>=Duration::from_secs(120)||
            s["video_id"]!=w.video.as_str()||s["policy_overrides"]["controller_mode"]!="cooperative");
        if self.restore.is_some()&&(!p_audio||invalid_wait||(shared&&shared_wait.is_none())){
            self.restore=None;self.audio_suppressed=true;self.idle_unmute_rearm_volume=None;
        }
        let fresh_evidence = |t: Option<Instant>| {
            t.is_some_and(|t| t.elapsed() < Duration::from_secs(15))
        };
        let mut restore_reason=Reason::MainContent;
        let restore_eligible = audio_allowed
            && !shared
            && self.shared_restore_ready(&s)
            && self.owned
            && s["mute_known"] == true
            && s["muted"] == true
            && num(&s["volume"]).is_some_and(|v| (0. ..=100.).contains(&v))
            // Within the existing bounded reconnect recovery window,
            // require a new complete, recent sample before unmuting.
            && (self.restore_until.is_none()
                || self.volume_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5)))
            // Past the original deadline, never use the weaker early
            // restore gate or acquire new ownership. Only fresh full
            // matching audio + confirmed main + exact current roster.
            && (!grace_only || (self.recovery_mute_confirmed && self.recovery_roster_exact
                && self.recovery_volume_matching
                && self.recovery_grace_until.is_some_and(|until|Instant::now()<until)
                && mode=="aggressive" && main && s["ad_active"]==false && self.pending_video.is_empty()
                && fresh_evidence(self.main_at) && !snoozed
                && s["command_pending"]==false && !self.audio_suppressed
                && num(&s["volume"]).map(|v|v as i64)==self.owned_volume))
            && match mode {
                "aggressive" => {
                    // After a confirmed preroll, a delayed previous-video
                    // Playing report must not restore audio while the TV's
                    // selected target is still pending. Early restore is
                    // already subject to the stricter receiver-ready gate.
                    let confirmed=main && (!self.preroll_owned || self.pending_video.is_empty()) && fresh_evidence(self.main_at);
                    if !confirmed{restore_reason=Reason::EarlyContent;}
                    (confirmed || early_ready)
                        && self.roster_seen
                        && self.screen_present
                        && num(&s["controller_count"]) == Some(1.)
                }
                "off" => {restore_reason=Reason::AutoMuteDisabled;true},
                _ => {
                    let confirmed=matches!(s["playback"].as_i64(), Some(1 | 2)) && fresh_evidence(self.content_at);
                    if !confirmed{restore_reason=Reason::EarlyContent;}
                    confirmed || early_ready
                }
            };
        if restore_eligible && !self.audio_suppressed {
            if self.restore.is_none() && self.restore_attempts_total < RESTORE_MAX_ATTEMPTS {
                let since = match mode {
                    "aggressive" => if main { self.main_at } else { self.early_at },
                    "off" => None,
                    _ => if early_ready { self.early_at } else { self.content_at },
                }
                .unwrap_or_else(Instant::now);
                self.restore = Some(Restore {
                    since,
                    attempts: 0,
                    last_sent: None,
                    volume_seq_at_send: self.volume_seq,
                    volume: num(&s["volume"]).unwrap() as i64,
                    shared_wait:None,
                });
            }
            let exhausted = self.restore_attempts_total >= RESTORE_MAX_ATTEMPTS;
            let give_up = exhausted
                && self.restore.as_ref().is_some_and(|r| {
                    self.volume_seq > r.volume_seq_at_send
                        && r.last_sent.is_some_and(|t| {
                            t.elapsed() >= restore_retry_delay(r.attempts)
                        })
                });
            if give_up {
                self.restore = None;
                self.unmute_sent = None;
            } else if let Some(r) = &mut self.restore {
                // Bounded uncertainty is handled above: attempts
                // spent and a fresh sample still shows muted means
                // stop sending, keep ownership for a later re-arm,
                // never force-unmute.
                {
                    let due = r.attempts == 0
                        || (self.volume_seq > r.volume_seq_at_send
                            && r.last_sent.is_some_and(|t| {
                                t.elapsed() >= restore_retry_delay(r.attempts)
                            }));
                    if due && !exhausted {
                        r.shared_wait=None;
                        r.attempts += 1;
                        r.last_sent = Some(Instant::now());
                        r.volume_seq_at_send = self.volume_seq;
                        self.restore_attempts_total += 1;
                        self.mute_at = Some(Instant::now());
                        self.invalidate_mute_credit();
                        self.unmute_sent.get_or_insert_with(Instant::now);
                        self.mute_sent = None;self.mute_sent_ad_started=None;
                        self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
                        self.selected_reason=Some(restore_reason);
                        return Some((
                            "setVolume".into(),
                            json!({"volume":s["volume"],"muted":false}),
                        ));
                    }
                }
            }
        } else if self.restore.as_ref().is_some_and(|r|r.shared_wait.is_none()) && mode != "off" {
            // Eligibility lost (buffering/paused regression, stale or
            // lost evidence, manual command pending): cancel the
            // episode. A timeout alone never sends a restore; fresh
            // content evidence may create a new episode, with the
            // per-ownership attempt budget retained.
            self.restore = None;
        }
        let p = &s["policy_overrides"];
        if urgent_only {
            return None;
        }
        let autoplay = p["auto_play"] == "1";
        let id = text(&s["video_id"]).to_owned();
        if !video(&id) {
            self.lookup_diag_key.clear();
            s["segment_fetch_status"]=Value::Null;s["segment_fetch_ms"]=Value::Null;
            return None;
        }
        // Exclude a listed candidate from even fetching segments/channel
        // metadata. For unlisted candidates keep the original asynchronous
        // prefetch (no additional delay); actual automatic seek additionally
        // requires the already-existing, current authenticated main-video
        // proof when the whitelist is nonempty. An uncertain identity or
        // known navigation in progress cannot authorize an automatic skip.
        // This is intentionally below all native-ad and audio decisions.
        self.whitelists.refresh(&s);
        let video_excluded=self.whitelists.videos.contains(&id);
        let video_gate_ready=self.whitelists.valid&&(self.whitelists.videos.is_empty()||
            (super::current_channel::ready(&s)&&self.pending_video.is_empty()));
        let fetch=p["skip_sponsorblock"]=="1"&&!video_excluded&&self.whitelists.valid;
        let plan=segment_modes::Plan::from_policy(p);
        let cats = plan.fetch_categories();
        let minimum = num(&p["minimum_skip_length"]).unwrap_or(1.);
        let mut key = format!("{id}:{cats}:{minimum}:{}", p["skip_sponsorblock"]);
        if video_excluded{key.push_str(":video-whitelist");}
        if !self.whitelists.valid{key.push_str(":whitelist-invalid");}
        if p.get(segment_modes::KEY).is_some() || s.get("_segment_policy_epoch").is_some(){
            key.push_str(&format!(":{}:{}",plan.encode(),s["_segment_policy_epoch"].as_u64().unwrap_or(0)));
        }
        if self.lookup_diag_key!=key {
            self.segment_source=None;
            self.lookup_diag_key=key.clone();
            self.lookup_generation=self.lookup_generation.wrapping_add(1);
            self.undo.invalidate();s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
            s["segment_fetch_status"]=if !fetch||cats=="none"{json!("disabled")}else{Value::Null};
            s["segment_fetch_ms"]=Value::Null;
        }
        #[cfg(any(test, feature = "handoff-runtime"))]
        if self.trial_metadata_task.as_ref().is_some_and(|t|t.joined()) {self.trial_metadata_task=None;}
        #[cfg(any(test, feature = "handoff-runtime"))]
        let metadata_ready=self.trial_metadata_task.is_none();
        #[cfg(not(any(test, feature = "handoff-runtime")))]
        let metadata_ready=true;
        if self.lookup_key != key && self.lookup.is_none() && metadata_ready && Instant::now() >= self.retry {
            let id = id.clone();
            let cats = cats.clone();
            s["segments"] = json!([]);

            let (tx, rx) = mpsc::channel();
            self.lookup = Some(rx);
            self.lookup_key = key.clone();
            let api_url=text(&self.cfg["sponsorblock_api_url"]).to_owned();
            let channel_whitelist=self.whitelists.channels.clone();
            let fetch = fetch && cats != "none";
            let generation=self.lookup_generation;
            self.lookup_request_generation=generation;
            s["segment_fetch_status"]=json!(if fetch{"pending"}else{"disabled"});
            s["segment_fetch_ms"]=Value::Null;
            let key = key.clone();
            let lookup=move |#[cfg(any(test, feature = "handoff-runtime"))] stop:Option<super::teardown_trial::Cancel>|{
                #[cfg(any(test, feature = "handoff-runtime"))]
                if stop.as_ref().is_some_and(|t|t.stopped()){return;}
                if !fetch{
                    let _=tx.send(LookupReply::Segments(generation,key,json!([]),"disabled",None));return;
                }
                let at=Instant::now();let result=segments(&api_url,&id,&cats,&plan,minimum);
                let ms=Some(at.elapsed().as_millis() as u64);
                #[cfg(any(test, feature = "handoff-runtime"))]
                if stop.as_ref().is_some_and(|t|t.stopped()){return;}
                let rows=match result{
                    Ok(rows)=>rows,
                    Err(_)=>{let _=tx.send(LookupReply::Segments(generation,key,Value::Null,"failed",ms));return;}
                };
                // Same required channel gate even for an empty result;
                // never retain unauthorized source rows for reprojection.
                if !channel_whitelist.is_empty(){
                    let chan=channel(&id);
                    let(data,status)=channel_gate(json!([]),"ready",channel_whitelist.as_slice(),&chan);
                    #[cfg(any(test, feature = "handoff-runtime"))]
                    if stop.as_ref().is_some_and(|t|t.stopped()){return;}
                    if status!="ready"{
                        let _=tx.send(LookupReply::Segments(generation,key,data,status,ms));return;
                    }
                }
                #[cfg(any(test, feature = "handoff-runtime"))]
                if stop.as_ref().is_some_and(|t|t.stopped()){return;}
                let _=tx.send(LookupReply::Source(generation,key,rows,minimum,ms));
            };
            #[cfg(not(any(test, feature = "handoff-runtime")))]
            let _=thread::Builder::new().name("metadata".into()).spawn(lookup);
            #[cfg(any(test, feature = "handoff-runtime"))]
            if let Some(group)=self.trial_metadata_group.as_ref(){
                let child_group=group.clone();
                match group.spawn("metadata-trial",move |stop|{
                    let _scope=net::trial_scope(child_group,Some(stop.clone()));
                    lookup(Some(stop));
                }){
                    Ok(task)=>self.trial_metadata_task=Some(task),
                    Err(_)=>{/* rx disconnect reports failure on the next read */}
                }
            } else {
                let _=thread::Builder::new().name("metadata".into()).spawn(move || lookup(None));
            }
        }
        if let Some(rx) = &self.lookup {
            match rx.try_recv() {
                Ok(LookupReply::Source(g,k,rows,minimum,ms)) => {
                    self.lookup=None;
                    if g==self.lookup_generation && k==key{
                        let list=segment_modes::merge_source(&rows,minimum,self.segment_duration);
                        if list.is_array(){
                            self.segment_source=segment_modes::duration_sensitive(&rows)
                                .then(||(rows,minimum,s["_segment_policy_epoch"].as_u64().unwrap_or(0)));
                            s["segment_fetch_status"]=json!(if list.as_array().unwrap().is_empty(){"empty"}else{"ready"});
                            s["segment_fetch_ms"]=json!(ms);s["segments"]=list;self.lookup_key=k;
                        }else{
                            self.segment_source=None;self.lookup_key.clear();self.retry=Instant::now()+Duration::from_secs(30);
                            s["segment_fetch_status"]=json!("failed");s["segment_fetch_ms"]=json!(ms);
                        }
                    }else{self.lookup_key.clear();}
                }
                Ok(LookupReply::Segments(g,k,list,status,ms)) => {
                    self.lookup=None;
                    if g==self.lookup_generation && k == key {
                        self.segment_source=None;
                        s["segment_fetch_status"]=json!(status);s["segment_fetch_ms"]=json!(ms);
                        if list.is_array() {
                            s["segments"] = list;
                            self.lookup_key = k
                        } else {
                            self.lookup_key.clear();
                            self.retry = Instant::now() + Duration::from_secs(30)
                        }
                    }else{
                        self.lookup_key.clear();
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.lookup = None;
                    if self.lookup_key==key&&self.lookup_request_generation==self.lookup_generation&&fetch&&cats!="none"{
                        s["segment_fetch_status"]=json!("failed");s["segment_fetch_ms"]=Value::Null;
                    }
                    self.lookup_key.clear();
                    self.retry = Instant::now() + Duration::from_secs(30);
                }
                _ => {}
            }
        }
        let segments_current=self.lookup_key==key;
        if !segments_current {
            // Never seek using stale metadata, but do not tie the receiver's
            // independent autoplay setting to a segment lookup/retry.
            s["segments"] = json!([]);
        }
        if enabled
            && fetch
            && segments_current
            && video_gate_ready
            && self.seek.is_none() && !self.seek_write_pending()
            && fresh
            && s["position_known"] == true
            && s["playback"] == 1
        {
            for item in s["segments"].as_array().into_iter().flatten() {
                if !item["mode"].is_null(){continue;} // only automatic rows may trigger seek
                let start=num(&item["start"])?;
                let end = num(&item["end"])?;
                if self.undo.bypasses(super::segment_undo::Epoch(self.lookup_generation),&id,pos,start,end,super::segment_undo::now_ms()){continue;}
                if pos + self.offset >= start
                    && pos < end - 0.3
                    && end <= num(&s["duration"]).unwrap_or(0.) + 0.5
                {
                    self.undo.begin_auto(super::segment_undo::Epoch(self.lookup_generation),&id,start,pos,end,self.offset,super::segment_undo::now_ms());
                    s["undo_segment_available"]=json!(false);if let Some(o)=s.as_object_mut(){o.remove("_undo_segment_target");}
                    self.seek = Some((pos, end, Instant::now()));
                    self.seek_measure_at=self.seek.map(|(_,_,t)|t);s["seek_confirm_ms"]=Value::Null;
                    self.reserve_seek_write(&mut s);
                    self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
                    self.selected_reason=Some(Reason::SegmentMatch);
                    return Some(("seekTo".into(), json!({"newTime":end})));
                }
            }
        }
        if enabled
            && !shared
            && s["autoplay"].is_string()
            && !self.autoplay_pending()
            && self.manual_deadline.is_none_or(|t| Instant::now() >= t)
        {
            let mode = if autoplay { "ENABLED" } else { "DISABLED" };
            if s["autoplay"] != mode {
                self.manual_deadline = Some(Instant::now() + Duration::from_secs(60));
                self.reserve_autoplay(&mut s);
                self.control_write_ticket=Some(self.control_writes.reserve(&mut s));
                self.selected_reason=Some(Reason::AutoplayMismatch);
                return Some(("setAutoplayMode".into(), json!({"autoplayMode":mode})));
            }
        }
        // Optional display work follows playback/audio and segment action
        // priority and is independent of segment retry and policy epoch.
        self.refresh_display_title(&id,&mut s);
        None
    }
}
fn channel(id: &str) -> String {
    let Ok(page) = net::bytes(&format!("https://www.youtube.com/watch?v={id}"), None) else {
        return String::new();
    };
    let html = String::from_utf8_lossy(&page);
    let Some((_, rest)) = html.split_once("var ytInitialPlayerResponse = ") else {
        return String::new();
    };
    let Some(Ok(v)) = serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()
    else {
        return String::new();
    };
    if v["videoDetails"]["videoId"] != id {
        return String::new();
    }
    text(&v["videoDetails"]["channelId"]).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_global_config_keeps_independent_per_tv_runtime() {
        // Allocation identity, not RSS: every TV uses one global config.
        for count in [1usize,4,16] {
            let devices=(0..count).map(|i|json!({"name":format!("TV {i}"),"screen_id":format!("Fixture_{i:04}")})).collect::<Vec<_>>();
            let cfg=Arc::new(json!({"join_name":"Fixture controller","sponsorblock_api_url":"https://example.invalid/api/","devices":devices}));
            let mut players=(0..count).map(|i| {
                let state=Arc::new(Mutex::new(json!({
                    "policy_overrides":{"skip_ads":if i%2==0 {"1"}else{"0"}},
                    "_segment_policy_epoch":0,
                    "_runtime_channel_whitelist":[],
                    "_runtime_video_whitelist":["abcdefghijk"]
                })));
                Player::new(state,PathBuf::from(format!("/nonexistent/sbtv-shared-config-{i}")),cfg.clone(),i as f64).unwrap()
            }).collect::<Vec<_>>();
            assert_eq!(Arc::strong_count(&cfg),count+1);
            for (i,p) in players.iter().enumerate() {
                assert!(Arc::ptr_eq(&cfg,&p.cfg));
                assert_eq!(p.offset,i as f64);
                assert_eq!(p.cfg["join_name"].as_str().unwrap_or("SponsorBlockTV"),"Fixture controller");
                assert_eq!(text(&p.cfg["sponsorblock_api_url"]),"https://example.invalid/api/");
                assert_eq!(p.state.lock().unwrap()["policy_overrides"]["skip_ads"],if i%2==0 {"1"}else{"0"});
                assert!(p.whitelists.videos.contains("abcdefghijk"));
                if i>0 {assert!(!Arc::ptr_eq(&players[0].state,&p.state));}
            }
            let first_state=players[0].state.clone();
            {
                let mut state=first_state.lock().unwrap();
                state["policy_overrides"]["skip_ads"]=json!("changed");
                state["_runtime_video_whitelist"]=json!(["01234567890"]);
                state["_segment_policy_epoch"]=json!(1);
                players[0].whitelists.refresh(&state);
            }
            assert!(players[0].whitelists.videos.contains("01234567890"));
            assert!(!players[0].whitelists.videos.contains("abcdefghijk"));
            for (i,p) in players.iter().enumerate().skip(1) {
                assert_eq!(p.state.lock().unwrap()["policy_overrides"]["skip_ads"],if i%2==0 {"1"}else{"0"});
                assert!(p.whitelists.videos.contains("abcdefghijk"));
                assert!(!p.whitelists.videos.contains("01234567890"));
            }
            drop(players);
            assert_eq!(Arc::strong_count(&cfg),1);
        }
        // Existing callers can still supply a plain Value.
        let p=Player::new(Arc::new(Mutex::new(json!({}))),PathBuf::from("/nonexistent/sbtv-shared-config-default"),json!({}),0.).unwrap();
        assert_eq!(p.cfg["join_name"].as_str().unwrap_or("SponsorBlockTV"),"SponsorBlockTV");
        assert_eq!(text(&p.cfg["sponsorblock_api_url"]),"");
    }
    fn player() -> Player {
        let s = Arc::new(Mutex::new(
            json!({"policy_overrides":{"controller_mode":"cooperative","skip_ads":"1","mute_ads":"1","skip_sponsorblock":"1","skip_categories":"sponsor","minimum_skip_length":"1"}}),
        ));
        let mut p = Player::new(
            s,
            PathBuf::from("/nonexistent/sbtv-test-stats"),
            json!({}),
            0.,
        )
        .unwrap();
        p.reset();
        p.retry = Instant::now() + Duration::from_secs(300);
        p
    }
    fn ready_playback(p:&mut Player){
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    }
    fn ad_content_event(p:&mut Player,ad:&str,content:Value,state:i64){
        p.event("adPlaying",&json!({"adVideoId":ad,"contentVideoId":content,"adState":state,"adCurrentTime":1,"adDuration":20}));
    }
    #[test]
    fn ad_content_metadata_promotes_only_after_independent_exact_current(){
        let mut p=player();
        ad_content_event(&mut p,"01234567890",json!("abcdefghijk"),1);
        assert_eq!(p.state.lock().unwrap()["video_id"],"");
        assert_eq!(p.ad.as_ref().unwrap().main_video_id,"");
        let tx=p.title.test_next_pending().expect("positive explicit ad content hint");
        tx.send(super::super::title_metadata::Reply(json!({"title":"Content","author_name":"Author"}),5)).map_err(|_|()).unwrap();
        ad_content_event(&mut p,"01234567890",json!("abcdefghijk"),1);
        assert_eq!(p.state.lock().unwrap()["title"],"");
        p.event("onAdStateChange",&json!({"adState":0}));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":3,"currentTime":0,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title"],"Content");
        assert!(!super::super::current_channel::ready(&p.state.lock().unwrap()));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":1,"duration":60}));
        let s=p.state.lock().unwrap();
        assert_eq!(s["title"],"Content");assert!(s["title_fetch_ms"].is_null());assert_eq!(s["video_id"],"abcdefghijk");
    }
    #[test]
    fn ad_content_identity_cannot_accelerate_unconfirmed_ad_exit(){
        // An actual positive hint may identify the requested content,
        // but the existing skip-sent timestamp is not an ad-end ACK.
        // A matching Playing frame before the reorder guard must remain
        // identical to the no-hint path (main ID not previously known).
        for hint in [Value::Null,json!("abcdefghijk")]{
            let mut p=player();
            p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
            ad_content_event(&mut p,"01234567890",hint,1);
            p.ad.as_mut().unwrap().skip_sent_at=Some(Instant::now());
            p.owned=true;
            p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":0,"duration":60}));
            assert!(p.ad.is_some());assert_eq!(p.state.lock().unwrap()["ad_active"],true);
            assert_eq!(p.state.lock().unwrap()["video_id"],"");
            if let Some((cmd,args))=p.tick(){assert!(cmd!="setVolume"||args["muted"]!=false);}
        }
    }
    #[test]
    fn ad_content_buffering_does_not_end_active_ad_or_promote_wrong_id(){
        for wrong in [false,true]{
            let mut p=player();
            ad_content_event(&mut p,"01234567890",json!("abcdefghijk"),1);
            let tx=p.title.test_next_pending().unwrap();
            tx.send(super::super::title_metadata::Reply(json!({"title":"Content"}),5)).map_err(|_|()).unwrap();
            ad_content_event(&mut p,"01234567890",json!("abcdefghijk"),1);
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":3,"adState":1,"adVideoId":"01234567890","adCurrentTime":2,"duration":60}));
            assert!(p.ad.is_some());assert_eq!(p.state.lock().unwrap()["title"],"");
            p.event("onAdStateChange",&json!({"adState":0}));
            let id=if wrong{"ABCDEFGHIJK"}else{"abcdefghijk"};
            p.event("nowPlaying",&json!({"videoId":id,"state":3,"currentTime":0,"duration":60}));
            assert_eq!(p.state.lock().unwrap()["title"],if wrong{""}else{"Content"});
            assert!(!super::super::current_channel::ready(&p.state.lock().unwrap()));
        }
    }
    #[test]
    fn ad_content_hint_nonpositive_conflicts_withdrawal_and_new_epoch_fail_closed(){
        let mut p=player();
        for bad in [Value::Null,json!("bad"),json!({}),json!("01234567890")]{
            ad_content_event(&mut p,"01234567890",bad,1);
            assert!(p.title.test_next_pending().is_none());
        }
        ad_content_event(&mut p,"01234567890",json!("abcdefghijk"),0);
        assert_eq!(p.ad.as_ref().unwrap().content_hint.as_deref(),Some("abcdefghijk"));
        assert!(p.title.test_next_pending().is_none());
        ad_content_event(&mut p,"01234567890",json!("abcdefghijk"),1);
        let old=p.title.test_next_pending().unwrap();
        ad_content_event(&mut p,"01234567890",json!("ABCDEFGHIJK"),1);
        assert!(old.send(super::super::title_metadata::Reply(json!({"title":"Old"}),5)).is_err());
        assert!(p.title.test_next_pending().is_none()); // no same-epoch retry
        ad_content_event(&mut p,"11111111111",json!("ABCDEFGHIJK"),1);
        let second=p.title.test_next_pending().unwrap();
        second.send(super::super::title_metadata::Reply(json!({"title":"Second"}),5)).map_err(|_|()).unwrap();
        ad_content_event(&mut p,"11111111111",json!("ABCDEFGHIJK"),1);
        ad_content_event(&mut p,"22222222222",json!("abcdefghijk"),1); // new ad retires completed candidate
        assert!(p.title.test_next_pending().is_some());
        ad_content_event(&mut p,"22222222222",Value::Null,1);
        p.event("onAdStateChange",&json!({"adState":0}));
        p.event("nowPlaying",&json!({"videoId":"ABCDEFGHIJK","state":1,"currentTime":1,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title"],"");
    }
    #[test]
    fn ad_content_navigation_disconnect_and_foreground_priority(){
        let mut p=player();
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        let foreground=p.title.test_pending();
        ad_content_event(&mut p,"01234567890",json!("ABCDEFGHIJK"),1);
        assert!(p.title.test_next_pending().is_none());
        assert!(foreground.send(super::super::title_metadata::Reply(json!({"title":"Current"}),5)).is_ok());
        p.reset();
        ad_content_event(&mut p,"01234567890",json!("ABCDEFGHIJK"),1);
        let old=p.title.test_next_pending().unwrap();
        p.event("playlistModified",&json!({"videoId":"abcdefghijk"}));
        assert!(old.send(super::super::title_metadata::Reply(json!({"title":"Old"}),5)).is_err());
        p.disconnect("network_error");p.reset();
        p.event("nowPlaying",&json!({"videoId":"ABCDEFGHIJK","state":1,"currentTime":1,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title"],"");
    }
    fn buffer_frame(p:&mut Player,pos:f64,loaded:f64,duration:f64){
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","state":1,
            "currentTime":pos,"loadedTime":loaded,"duration":duration}));
    }
    fn buffer_value(p:&Player)->Option<f64>{p.state.lock().unwrap().get("buffered_fraction").and_then(Value::as_f64)}
    #[test]
    fn buffer_accepts_only_complete_current_playing_samples(){
        let mut p=player();buffer_frame(&mut p,12.,30.,60.);assert_eq!(buffer_value(&p),Some(0.5));
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":"1","currentTime":"14","loadedTime":"31","duration":"60"}));
        assert_eq!(buffer_value(&p),Some(31./60.));
        for bad in [Value::Null,json!("NaN"),json!(-1.),json!(13.),json!(61.),json!({})] {
            p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":14.,
                "loadedTime":bad,"duration":60.}));assert_eq!(buffer_value(&p),None);
            buffer_frame(&mut p,12.,30.,60.);assert_eq!(buffer_value(&p),Some(0.5));
        }
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":14.,"duration":60.}));
        assert_eq!(buffer_value(&p),None);
        buffer_frame(&mut p,0.,0.,60.);assert_eq!(buffer_value(&p),Some(0.));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","state":3,"currentTime":0,"loadedTime":0,"duration":0}));
        assert_eq!(buffer_value(&p),None);
        for loaded in [0,40] {
            buffer_frame(&mut p,12.,30.,60.);
            p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":0,"currentTime":12,"loadedTime":loaded,"duration":60}));
            assert_eq!(buffer_value(&p),None);
        }
    }
    #[test]
    fn buffer_nonce_navigation_ad_and_reconnect_are_fail_closed(){
        let mut p=player();buffer_frame(&mut p,12.,30.,60.);assert!(p.buffer_nonce_ready);
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":13,"loadedTime":40,"duration":60}));
        assert_eq!(buffer_value(&p),None);assert!(!p.buffer_nonce_ready);
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":14,"loadedTime":40,"duration":60}));
        assert_eq!(buffer_value(&p),None);
        buffer_frame(&mut p,12.,30.,60.);
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","cpn":"CPNfixture_B0002","state":1,"currentTime":1,"loadedTime":20,"duration":60}));
        assert_eq!(buffer_value(&p),Some(20./60.));
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":15,"loadedTime":50,"duration":60}));
        assert_eq!(buffer_value(&p),Some(20./60.)); // rejected retired frame cannot change fresh evidence
        p.event("playlistModified",&json!({"videoId":"lmnopqrstuv"}));assert_eq!(buffer_value(&p),None);
        p.event("nowPlaying",&json!({"videoId":"lmnopqrstuv","cpn":"CPNfixture_C0003","state":1,"currentTime":2,"loadedTime":30,"duration":60}));
        assert_eq!(buffer_value(&p),Some(0.5));
        p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
        assert_eq!(buffer_value(&p),None);
        p.disconnect("network_error");p.reset();p.event("onVolumeChanged",&json!({"muted":false,"volume":42}));
        p.event("onStateChange",&json!({"cpn":"CPNfixture_C0003","state":1,"currentTime":3,"loadedTime":30,"duration":60}));
        assert_eq!(buffer_value(&p),None);
    }
    #[test]
    fn buffer_expires_and_never_survives_seek_or_projection_past_loaded(){
        let mut p=player();buffer_frame(&mut p,12.,30.,60.);
        let state=p.state.clone();let now=Instant::now();
        p.expire_buffer(&mut state.lock().unwrap(),now,30.);assert_eq!(buffer_value(&p),Some(0.5));
        p.expire_buffer(&mut state.lock().unwrap(),now,30.1);assert_eq!(buffer_value(&p),None);
        buffer_frame(&mut p,12.,30.,60.);
        p.expire_buffer(&mut state.lock().unwrap(),now+Duration::from_secs(16),12.);assert_eq!(buffer_value(&p),None);
        buffer_frame(&mut p,12.,30.,60.);
        p.reserve_seek_write(&mut state.lock().unwrap());assert_eq!(buffer_value(&p),None);
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":20,"loadedTime":40,"duration":60}));
        assert_eq!(buffer_value(&p),None);assert!(!p.buffer_nonce_ready);
        // Transport has really relinquished the automatic seek ticket.
        drop(p.take_seek_write_ticket());
        p.publish_seek_busy(&mut state.lock().unwrap());
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":20,"loadedTime":40,"duration":60}));
        assert_eq!(buffer_value(&p),None);
        buffer_frame(&mut p,20.,40.,60.);
        assert_eq!(buffer_value(&p),Some(40./60.));
        // Stopped/buffering state invalidates even the same CPN proof.
        for code in [0,3,-2]{
            p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":code,"currentTime":20,"loadedTime":40,"duration":60}));
            assert_eq!(buffer_value(&p),None);assert!(!p.buffer_nonce_ready);
            p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":21,"loadedTime":41,"duration":60}));
            assert_eq!(buffer_value(&p),None);buffer_frame(&mut p,20.,40.,60.);assert!(buffer_value(&p).is_some());
        }
        // Malformed command_pending is not synthesized by receiver events.
        state.lock().unwrap()["command_pending"]=Value::Null;
        buffer_frame(&mut p,20.,40.,60.);assert_eq!(buffer_value(&p),None);assert!(!p.buffer_nonce_ready);
        assert!(state.lock().unwrap()["command_pending"].is_null());
        state.lock().unwrap()["command_pending"]=json!(false);
        p.event("onStateChange",&json!({"cpn":"CPNfixture_A0001","state":1,"currentTime":21,"loadedTime":41,"duration":60}));
        assert_eq!(buffer_value(&p),None);
        buffer_frame(&mut p,20.,40.,60.);assert!(buffer_value(&p).is_some());

        // The payload gate itself must reject malformed pending flags.
        // apply_event independently republishes auto_seek_pending from
        // actual retained writer/seek state BEFORE observe_buffer, so a
        // malformed public mirror cannot stand in for an outstanding seek.
        {let mut s=state.lock().unwrap();p.clear_buffer(&mut s);s["auto_seek_pending"]=Value::Null;}
        let frame=json!({"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","state":1,"currentTime":20,"loadedTime":40,"duration":60});
        p.observe_buffer("nowPlaying",&frame);
        assert_eq!(buffer_value(&p),None);assert!(!p.buffer_nonce_ready);
        assert!(state.lock().unwrap()["auto_seek_pending"].is_null());
        assert!(p.seek.is_none());assert!(!p.seek_write_pending());
        p.event("nowPlaying",&frame);
        assert_eq!(state.lock().unwrap()["auto_seek_pending"],false);
        assert_eq!(buffer_value(&p),Some(40./60.));
        // Conversely a real retained writer cannot be hidden by a corrupt
        // public mirror. Accepted receiver data repairs it to true.
        p.reserve_seek_write(&mut state.lock().unwrap());
        state.lock().unwrap()["auto_seek_pending"]=Value::Null;
        p.event("nowPlaying",&frame);
        assert!(p.seek_write_pending());
        assert_eq!(state.lock().unwrap()["auto_seek_pending"],true);
        assert_eq!(buffer_value(&p),None);assert!(!p.buffer_nonce_ready);
        drop(p.take_seek_write_ticket());p.publish_seek_busy(&mut state.lock().unwrap());
    }
    // Model the published Lounge event shapes: nowPlaying carries explicit
    // videoId + CPN; onStateChange may carry CPN but omit videoId.
    // This is a synthetic same-reader ordering fixture, not a captured TV
    // trace or proof that every receiver supplies CPN.
    fn cpn_same_reader_successive_titles() -> Player {
        let mut p = player();
        let controller = Some("fixture-controller");
        p.event_from_session("nowPlaying", &json!({
            "videoId":"abcdefghijk","cpn":"CPNfixture_A0001","state":"1",
            "currentTime":"12","duration":"60"
        }), controller);
        p.event_from_session("onStateChange", &json!({
            "cpn":"CPNfixture_A0001","state":"1","currentTime":"13","duration":"60"
        }), controller);
        assert_eq!(p.pos, 13.);
        p.event_from_session("nowPlaying", &json!({
            "videoId":"lmnopqrstuv","cpn":"CPNfixture_B0002","state":"1",
            "currentTime":"5","duration":"120"
        }), controller);
        assert_eq!(p.state.lock().unwrap()["video_id"], "lmnopqrstuv");
        assert_eq!(p.pos, 5.);
        p
    }
    #[test]
    fn cpn_same_reader_current_frame_updates_position() {
        let mut p = cpn_same_reader_successive_titles();
        let generation = p.lookup_generation;
        p.event_from_session("onStateChange", &json!({
            "cpn":"CPNfixture_B0002","state":"1","currentTime":"6","duration":"120"
        }), Some("fixture-controller"));
        assert_eq!(p.pos, 6.);
        assert_eq!(p.lookup_generation, generation);
        let state = p.state.lock().unwrap();
        assert_eq!(state["video_id"], "lmnopqrstuv");
        assert_eq!(state["duration"], 120.);
        assert_eq!(state["playback"], 1);
    }
    #[test]
    fn cpn_same_reader_retired_frame_must_not_mutate_current_playback() {
        let mut p = cpn_same_reader_successive_titles();
        let generation = p.lookup_generation;
        p.event_from_session("onStateChange", &json!({
            "cpn":"CPNfixture_A0001","state":"2","currentTime":"40","duration":"60"
        }), Some("fixture-controller"));
        let state = p.state.lock().unwrap();
        assert_eq!(state["video_id"], "lmnopqrstuv");
        // The old frame has no explicit videoId, but its previously observed
        // nonce belongs to A. B must not inherit A's duration/state/position.
        assert_eq!((p.pos, state["duration"].as_f64(), state["playback"].as_i64()),
                   (5., Some(120.), Some(1)));
        assert_eq!(p.lookup_generation, generation);
    }
    #[test]
    fn cpn_same_reader_stale_and_unknown_cannot_confirm_or_refresh() {
        let mut p=cpn_same_reader_successive_titles();
        p.screen_present=true;p.roster_seen=true;
        p.pending=Some((json!({"action":"pause"}),json!({}),json!("lmnopqrstuv"),Instant::now()));
        p.state.lock().unwrap()["command_pending"]=json!(true);
        let before=(p.last,p.playback_at,p.content_at,p.sample,p.lookup_generation);
        for nonce in ["CPNfixture_A0001","CPNfixture_C0003"] {
            let d=json!({"cpn":nonce,"state":"2","currentTime":"40","duration":"60"});
            assert!(!p.debug_confirmed("onStateChange",&d));
            p.event_from_session("onStateChange",&d,Some("fixture-controller"));
            assert_eq!((p.last,p.playback_at,p.content_at,p.sample,p.lookup_generation),before);
            assert_eq!(p.pos,5.);assert!(p.pending.is_some());
            assert_eq!(p.state.lock().unwrap()["command_pending"],true);
        }
        // Explicit fresh sample for the same video/user restart establishes
        // the new nonce; an unknown nonce alone never does so.
        p.event_from_session("nowPlaying",&json!({"videoId":"lmnopqrstuv","cpn":"CPNfixture_C0003","state":"2","currentTime":"6","duration":"120"}),Some("fixture-controller"));
        assert!(p.pending.is_none());assert_eq!(p.pos,6.);
        assert_eq!(p.playback_nonce.as_ref().map(|(n,_)|n.as_str()),Some("CPNfixture_C0003"));
        assert!(p.retired_playback_nonces.iter().any(|n|n=="CPNfixture_B0002"));
    }
    #[test]
    fn cpn_same_reader_contradiction_legacy_and_reset() {
        let mut p=cpn_same_reader_successive_titles();
        // Current nonce cannot describe a different explicit video.
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","cpn":"CPNfixture_B0002","state":1,"currentTime":8,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["video_id"],"lmnopqrstuv");assert_eq!(p.pos,5.);
        // Missing and unsupported/malformed nonce formats remain legacy.
        p.event("onStateChange",&json!({"state":1,"currentTime":7,"duration":120}));
        assert_eq!(p.pos,7.);
        p.event("onStateChange",&json!({"cpn":"unsupported","state":1,"currentTime":8,"duration":120}));
        assert_eq!(p.pos,8.);
        // A valid explicit new video without CPN changes media normally,
        // but retires the old proven binding.
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":9,"duration":90}));
        assert!(p.playback_nonce.is_none());assert_eq!(p.pos,9.);
        p.event("onStateChange",&json!({"cpn":"CPNfixture_B0002","state":2,"currentTime":40,"duration":120}));
        assert_eq!(p.pos,9.);
        p.reset();
        assert!(p.playback_nonce.is_none());assert!(p.retired_playback_nonces.is_empty());
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","state":1,"currentTime":3,"duration":60}));
        assert_eq!(p.pos,3.);
    }
    #[test]
    fn cpn_same_reader_bounded_history_and_ad_volume_parity(){
        let mut p=cpn_same_reader_successive_titles();
        for i in 0..20 {
            p.event("nowPlaying",&json!({"videoId":"lmnopqrstuv","cpn":format!("CPNfixture_{:05}",i),"state":1,"currentTime":5,"duration":120}));
        }
        assert_eq!(p.retired_playback_nonces.len(),16);
        assert_eq!(p.playback_nonce.as_ref().map(|(n,_)|n.as_str()),Some("CPNfixture_00019"));
        p.event("onVolumeChanged",&json!({"cpn":"CPNfixture_00018","volume":42,"muted":false}));
        assert_eq!(p.state.lock().unwrap()["volume"],42);
        p.event("adPlaying",&json!({"cpn":"CPNfixture_00018","adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
        assert!(p.ad.is_some());assert_eq!(p.state.lock().unwrap()["ad_active"],true);
    }
    #[test]
    fn automatic_admission_reason_not_inferred_from_later_status(){
        let mut p=player();ready_playback(&mut p);p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
        let (cmd,args)=p.tick().unwrap();assert_eq!(cmd,"skipAd");p.observe_auto_queued(&cmd,args["muted"].as_bool());
        assert_eq!(p.state.lock().unwrap()["observability_summary"]["latest"]["reason"],"ad_skippable");
        p.observe_auto_transport(false,true);assert_eq!(p.state.lock().unwrap()["observability_summary"]["latest"]["phase"],"transport_accepted");
        p.reset();assert!(p.selected_reason.is_none());
        let mut p=player();ready_playback(&mut p);p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
        let (cmd,args)=p.tick().unwrap();assert_eq!(cmd,"setVolume");p.observe_auto_queued(&cmd,args["muted"].as_bool());assert_eq!(p.state.lock().unwrap()["observability_summary"]["latest"]["reason"],"advertisement");
        let mut p=player();ready_playback(&mut p);install_segment_fixture(&mut p,"abcdefghijk");p.lookup_diag_key=p.lookup_key.clone();let (cmd,args)=p.tick().unwrap();assert_eq!(cmd,"seekTo");p.observe_auto_queued(&cmd,args["muted"].as_bool());assert_eq!(p.state.lock().unwrap()["observability_summary"]["latest"]["reason"],"segment_match");
        let mut p=autoplay_fixture();let (cmd,args)=p.tick().unwrap();p.observe_auto_queued(&cmd,args["muted"].as_bool());assert_eq!(p.state.lock().unwrap()["observability_summary"]["latest"]["reason"],"autoplay_mismatch");
    }
    #[test]
    fn removed_schedule_and_dry_run_cannot_gate_live_skip(){
        for legacy in [json!({"enabled":true,"windows":[{"days":127,"start":60,"end":120}]}),json!({"enabled":true,"windows":[]})] {
            let mut p=player();ready_playback(&mut p);
            {let mut s=p.state.lock().unwrap();s["policy_overrides"]["automation_schedule"]=legacy;s["dry_run_active"]=json!(true);}
            p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
            assert_eq!(p.tick().unwrap().0,"skipAd");
        }
    }
    #[test]
    fn control_write_ticket_remains_busy_across_reset(){
        let mut p=player();ready_playback(&mut p);p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
        assert_eq!(p.tick().unwrap().0,"skipAd");let ticket=p.take_control_write_ticket().expect("exact writer reservation");p.reset();ready_playback(&mut p);
        assert_eq!(p.state.lock().unwrap()[super::super::control_writes::WRITE_BUSY],true);
        drop(ticket);p.refresh_statistics();assert_eq!(p.state.lock().unwrap()[super::super::control_writes::WRITE_BUSY],false);
    }
    fn whitelist_player(list:Value)->Player {
        let state=Arc::new(Mutex::new(json!({"policy_overrides":{
            "controller_mode":"cooperative","skip_ads":"1","mute_ads":"1",
            "skip_sponsorblock":"1","skip_categories":"sponsor","minimum_skip_length":"1"}})));
        let mut p=Player::new(state,PathBuf::from("/nonexistent/sbtv-test-stats"),
            json!({"video_whitelist":list}),0.).unwrap();
        p.reset();p.retry=Instant::now()+Duration::from_secs(300);p
    }
    fn install_segment_fixture(p:&mut Player,id:&str) {
        p.lookup_key=format!("{id}:sponsor:1:\"1\"");
        p.state.lock().unwrap()["segments"]=json!([{"start":10,"end":30}]);
    }
    #[test]
    fn video_whitelist_strict_typed_bounded_case_sensitive_ids() {
        let legacy=VideoWhitelist::from_config(&json!({"video_whitelist":[
            {"id":"abcdefghijk","name":"Label"},{"id":"ABCDEFghi_j","name":"Different"}]})).unwrap();
        assert!(legacy.contains("abcdefghijk")&&legacy.contains("ABCDEFghi_j"));
        assert!(!legacy.contains("Abcdefghijk")&&!legacy.contains("UCabcdefghijklmnopqrstuv"));
        let portable=VideoWhitelist::from_config(&json!({"video_whitelist":["01234567890","abcdefghijk"]})).unwrap();
        assert!(portable.contains("abcdefghijk")&&portable.contains("01234567890"));
        assert!(VideoWhitelist::from_config(&json!({})).unwrap().is_empty());
        assert!(VideoWhitelist::from_config(&json!({"video_whitelist":[]})).unwrap().is_empty());
        for invalid in [json!(null),json!("abcdefghijk"),json!(["short"]),
            json!(["UCabcdefghijklmnopqrstuv"]),json!(["abcdef/ghij"]),
            json!(["abcdefghijk","abcdefghijk"]),json!([{"id":"abcdefghijk"},{"id":"abcdefghijk"}]),
            json!(["abcdefghijk",{"id":"01234567890"}]),json!([{"id":1}]),json!([{"name":"Missing"}])] {
            assert!(VideoWhitelist::from_config(&json!({"video_whitelist":invalid})).is_err());
        }
        let max=(0..VideoWhitelist::MAX).map(|n|format!("{n:011}")).collect::<Vec<_>>();
        assert!(VideoWhitelist::from_config(&json!({"video_whitelist":max})).is_ok());
        let over=(0..=VideoWhitelist::MAX).map(|n|format!("{n:011}")).collect::<Vec<_>>();
        assert!(VideoWhitelist::from_config(&json!({"video_whitelist":over})).is_err());
    }
    #[test]
    fn video_whitelist_excludes_loaded_segments_but_not_first_tick_on_other_verified_video() {
        let mut p=whitelist_player(json!(["abcdefghijk"]));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        // Stale segment data from a non-excluded lookup key cannot dispatch.
        install_segment_fixture(&mut p,"abcdefghijk");
        assert!(p.tick().is_none());
        {let s=p.state.lock().unwrap();assert_eq!(s["segments"],json!([]));assert_eq!(s["segment_fetch_status"],"disabled");}
        assert!(p.lookup.is_none());
        // Exact case matters. Switching to another confirmed video permits
        // the ORIGINAL first eligible tick, not an additional timer or RPC.
        p.event("nowPlaying",&json!({"videoId":"Abcdefghijk","state":1,"currentTime":12,"duration":60}));
        install_segment_fixture(&mut p,"Abcdefghijk");
        assert_eq!(p.tick().unwrap(),("seekTo".to_owned(),json!({"newTime":30.})));
    }
    #[test]
    fn video_whitelist_unknown_or_navigating_identity_cannot_authorize_seek_until_verified() {
        let mut p=whitelist_player(json!(["abcdefghijk"]));
        // Cached identity and position are not a same-frame authenticated
        // main-video proof; prefetch may still have completed.
        p.event("nowPlaying",&json!({"state":1}));
        p.event("nowPlaying",&json!({"videoId":"01234567890","currentTime":12,"duration":60}));
        install_segment_fixture(&mut p,"01234567890");
        assert!(!super::super::current_channel::ready(&p.state.lock().unwrap()));
        assert!(p.tick().is_none());
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":12,"duration":60}));
        assert!(super::super::current_channel::ready(&p.state.lock().unwrap()));
        // Known navigation toward a different candidate temporarily blocks
        // an old-video seek even if the old positive frame remains cached.
        p.event("hasPreviousNextChanged",&json!({"videoId":"abcdefghijk","hasNext":true}));
        assert!(!p.pending_video.is_empty());assert!(p.tick().is_none());
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        install_segment_fixture(&mut p,"abcdefghijk");assert!(p.tick().is_none());
        p.reset(); // stale proof must not survive connection generation
        p.event("nowPlaying",&json!({"state":1}));
        p.event("nowPlaying",&json!({"videoId":"01234567890","currentTime":12,"duration":60}));
        p.retry=Instant::now()+Duration::from_secs(300);
        install_segment_fixture(&mut p,"01234567890");assert!(p.tick().is_none());
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":12,"duration":60}));
        assert_eq!(p.tick().unwrap().0,"seekTo");
    }
    #[test]
    fn current_quick_add_proof_is_invalidated_during_external_navigation() {
        const EPOCH:&str="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let source=|p:&Player|super::super::current_channel::source(&p.state.lock().unwrap(),EPOCH);
        for event in ["playlistModified","onPlaylistModified","nowPlayingPlaylist",
            "hasPreviousNextChanged","onHasPreviousNextChanged"] {
            let mut p=player();
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
            let old=source(&p).unwrap();assert_eq!(old["video_id"],"abcdefghijk");
            // A same-video playlist/next refresh is not navigation and
            // does not evict an already confirmed context.
            p.event(event,&json!({"videoId":"abcdefghijk","hasNext":true}));
            assert_eq!(source(&p),Some(old.clone()),"{event}");
            p.event(event,&json!({"videoId":"01234567890","hasNext":true}));
            assert!(source(&p).is_none(),"{event}");
            // A repeated old positive frame during the known transition
            // must not mint a new quick-add context for the outgoing video.
            p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":13,"duration":60}));
            assert!(source(&p).is_none(),"{event}");
            // Even the new ID + position without explicit main state is
            // insufficient; only the complete receiver playback proof wins.
            p.event("nowPlaying",&json!({"videoId":"01234567890","currentTime":1,"duration":60}));
            assert!(source(&p).is_none(),"{event}");
            p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":1,"duration":60}));
            let new=source(&p).unwrap();assert_eq!(new["video_id"],"01234567890");
            assert_ne!(new["context"],old["context"],"{event}");
        }
    }
    fn publish_whitelist_fixture(p:&mut Player,channels:Value,videos:Value) {
        let mut s=p.state.lock().unwrap();
        s[RUNTIME_CHANNEL_WHITELIST]=channels;s[RUNTIME_VIDEO_WHITELIST]=videos;
        super::super::invalidate_segment_policy(&mut s,segment_modes::KEY);
    }
    fn current_segment_key(p:&Player,id:&str)->String {
        let s=p.state.lock().unwrap();let policy=&s["policy_overrides"];
        let plan=segment_modes::Plan::from_policy(policy);
        let mut key=format!("{id}:{}:1:{}",plan.fetch_categories(),policy["skip_sponsorblock"]);
        if policy.get(segment_modes::KEY).is_some()||s.get("_segment_policy_epoch").is_some(){
            key.push_str(&format!(":{}:{}",plan.encode(),s["_segment_policy_epoch"].as_u64().unwrap_or(0)));
        }
        key
    }
    #[test]
    fn runtime_whitelist_snapshot_replaces_both_lists_and_rejects_stale_lookup_generation() {
        let mut p=whitelist_player(json!([]));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.tick(); // deferred retry: establish the pre-update generation/key without network
        let old_key=p.lookup_diag_key.clone();let old_gen=p.lookup_generation;
        p.lookup_key=old_key.clone();
        let(tx,rx)=mpsc::channel();p.lookup=Some(rx);
        tx.send(LookupReply::Segments(old_gen,old_key,json!([{"start":10,"end":30}]),"ready",Some(1))).unwrap();
        // The transaction publishes paired lists and one epoch under state lock.
        publish_whitelist_fixture(&mut p,json!(["UCabcdefghijklmnopqrstuv"]),json!(["abcdefghijk"]));
        assert!(p.tick().is_none());
        assert_ne!(p.lookup_generation,old_gen);
        assert!(p.whitelists.valid&&p.whitelists.videos.contains("abcdefghijk"));
        assert_eq!(p.whitelists.channels.as_slice(),&[json!("UCabcdefghijklmnopqrstuv")]);
        assert_eq!(p.state.lock().unwrap()["segments"],json!([]));
        assert_eq!(channel_gate(json!([{"start":10,"end":30}]),"ready",&p.whitelists.channels,"UCabcdefghijklmnopqrstuv").1,"disabled");
        // A later, valid commit can remove both exclusions. Current video
        // becomes eligible on the first tick with fresh current metadata;
        // no old generation result can be reused.
        p.lookup=None;drop(tx);
        publish_whitelist_fixture(&mut p,json!([]),json!([]));
        p.lookup_key=current_segment_key(&p,"abcdefghijk");
        p.state.lock().unwrap()["segments"]=json!([{"start":10,"end":30}]);
        assert_eq!(p.tick().unwrap().0,"seekTo");
        assert!(p.whitelists.valid&&p.whitelists.videos.is_empty()&&p.whitelists.channels.is_empty());
    }
    #[test]
    fn runtime_whitelist_malformed_managed_pair_fails_closed_without_falling_back() {
        let mut p=whitelist_player(json!([]));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        // The adapter should reject this before commit; defend against a
        // missing/malformed paired list rather than silently allowing seeks.
        publish_whitelist_fixture(&mut p,json!([]),json!(["invalid"]));
        p.lookup_key=current_segment_key(&p,"abcdefghijk");
        p.state.lock().unwrap()["segments"]=json!([{"start":10,"end":30}]);
        assert!(p.tick().is_none());assert!(!p.whitelists.valid);
        // Native ad control is unaffected even on this invalid snapshot.
        p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
        assert_eq!(p.tick().unwrap().0,"skipAd");
    }
    #[test]
    fn whitelist_live_admission_has_exact_auto_seek_reservation_across_reset() {
        let mut p=whitelist_player(json!([]));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        install_segment_fixture(&mut p,"abcdefghijk");assert_eq!(p.tick().unwrap().0,"seekTo");
        assert_eq!(p.state.lock().unwrap()[RUNTIME_SEEK_BUSY],true);
        assert_eq!(p.state.lock().unwrap()["auto_seek_pending"],true);
        let post_ticket=p.take_seek_write_ticket().unwrap();
        p.reset(); // old writer still owns exactly this queued/in-flight seek
        assert_eq!(p.state.lock().unwrap()[RUNTIME_SEEK_BUSY],true);
        assert_eq!(p.state.lock().unwrap()["auto_seek_pending"],true);
        assert!(!p.handoff_trial_clean());
        // Even a new receiver session must not select a second auto-seek
        // until the old writer has retired. No sleeps or actual I/O.
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":12,"duration":60}));
        p.retry=Instant::now()+Duration::from_secs(300);
        install_segment_fixture(&mut p,"01234567890");assert!(p.tick().is_none());
        drop(post_ticket);p.refresh_statistics();
        assert_eq!(p.state.lock().unwrap()[RUNTIME_SEEK_BUSY],false);
        assert_eq!(p.state.lock().unwrap()["auto_seek_pending"],false);
        assert_eq!(p.tick().unwrap().0,"seekTo");
    }
    #[test]
    fn video_whitelist_does_not_change_native_ad_skip_mute_or_audio_restore() {
        let mut p=whitelist_player(json!([{"id":"abcdefghijk","name":"Label"}]));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
        p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
        assert_eq!(p.tick().unwrap().0,"skipAd");assert!(!p.owned);
        p.event("onAdStateChange",&json!({"adState":1082}));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":13,"duration":60}));
        p.event("adPlaying",&json!({"adVideoId":"01234567891","adState":1,"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap(),("setVolume".to_owned(),json!({"volume":42,"muted":true})));
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        p.event("onAdStateChange",&json!({"adState":0}));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":14,"duration":60}));
        assert_eq!(p.tick().unwrap(),("setVolume".to_owned(),json!({"volume":42,"muted":false})));
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));assert!(!p.owned);
    }
    #[test]
    fn name_cache_record_strict_without_serde_derive(){
        let valid=r#"{"schema":1,"device":"fixture","name":"Living Room","source":"lounge_receiver"}"#;
        let record=serde_json::from_str::<NameCacheRecord>(valid).unwrap();
        assert_eq!(record.schema,1);assert_eq!(record.device,"fixture");
        assert_eq!(record.name,"Living Room");assert_eq!(record.source,"lounge_receiver");
        for invalid in [
            r#"{"schema":1,"schema":1,"device":"fixture","name":"Living Room","source":"lounge_receiver"}"#,
            r#"{"schema":1,"device":"fixture","name":"Living Room","name":"Other","source":"lounge_receiver"}"#,
            r#"{"schema":1,"device":"fixture","name":"Living Room","source":"lounge_receiver","extra":0}"#,
            r#"{"schema":1,"device":"fixture","name":"Living Room"}"#,
            r#"{"schema":"1","device":"fixture","name":"Living Room","source":"lounge_receiver"}"#,
            r#"{"schema":1,"device":"fixture","name":42,"source":"lounge_receiver"}"#,
            r#"[1,"fixture","Living Room","lounge_receiver"]"#,
        ] { assert!(serde_json::from_str::<NameCacheRecord>(invalid).is_err()); }
    }
    #[test]
    fn last_known_name_survives_disconnect_restart_and_invalid_samples(){
        use std::os::unix::fs::{DirBuilderExt,PermissionsExt,symlink};
        let dir=std::env::temp_dir().join(format!("sbtv-name-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path=dir.join("name.json");let screen="screen_fixture_123";let device="test-device";
        let mut p=player();p.init_receiver_name_cache(path.clone(),screen,device);
        let roster=|n:&str|json!({"devices":[{"type":"LOUNGE_SCREEN","screenId":screen,"name":n}]});
        p.observe_receiver_name(&roster("Living Room"),screen,&[]);
        assert!(p.state.lock().unwrap()["last_reported_name"].is_null()); // no live proof yet
        p.event("onStateChange",&json!({"state":2}));
        assert_eq!(p.state.lock().unwrap()["last_reported_name"],"Living Room");
        p.flush_receiver_name();assert_eq!(fs::metadata(&path).unwrap().permissions().mode()&0o777,0o600);
        let before=fs::read(&path).unwrap();
        p.disconnect("offline");p.set_retry(1,1000,"offline");p.reset();
        {let s=p.state.lock().unwrap();assert!(s["reported_name"].is_null());assert_eq!(s["last_reported_name"],"Living Room");}
        p.observe_receiver_name(&roster("YouTube on TV"),screen,&[]);p.event("onStateChange",&json!({"state":2}));
        assert_eq!(p.state.lock().unwrap()["last_reported_name"],"Living Room");p.flush_receiver_name();assert_eq!(fs::read(&path).unwrap(),before);
        p.observe_receiver_name(&json!({"devices":[{"type":"LOUNGE_SCREEN","screenId":"wrong_screen","name":"Other TV"}]}),screen,&[]);
        assert_eq!(p.state.lock().unwrap()["last_reported_name"],"Living Room");
        let mut next=player();next.init_receiver_name_cache(path.clone(),screen,device);
        assert_eq!(next.state.lock().unwrap()["last_reported_name"],"Living Room");assert!(!next.connected());
        p.observe_receiver_name(&roster("New TV Name"),screen,&[]);
        assert_eq!(p.state.lock().unwrap()["last_reported_name"],"New TV Name");
        p.flush_receiver_name();assert_eq!(fs::read(&path).unwrap(),before); // rate limit
        p.name_write_after=Instant::now();p.flush_receiver_name();
        assert_eq!(read_receiver_name_cache(&path,screen,device).unwrap().unwrap().0,"New TV Name");
        next=player();next.init_receiver_name_cache(path.clone(),screen,device);
        assert_eq!(next.state.lock().unwrap()["last_reported_name"],"New TV Name");
        assert!(read_receiver_name_cache(&path,screen,"other-device").is_err());
        let link=dir.join("link");symlink(&path,&link).unwrap();assert!(read_receiver_name_cache(&link,screen,device).is_err());
        fs::remove_file(&link).unwrap();fs::set_permissions(&path,fs::Permissions::from_mode(0o644)).unwrap();assert!(read_receiver_name_cache(&path,screen,device).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn handoff_online_playing_paused_requires_fresh_clean_audio_and_no_pending(){
        let mut p=player();
        {let mut s=p.state.lock().unwrap();s["connection"]=json!("connected");s["playback"]=json!(1);
         s["mute_known"]=json!(true);s["muted"]=json!(false);s["volume"]=json!(32);}
        p.content_at=Some(Instant::now());
        p.volume_at=Some(Instant::now());
        assert!(p.handoff_online_clean());
        p.state.lock().unwrap()["playback"]=json!(2);
        assert!(p.handoff_online_clean());
        p.state.lock().unwrap()["command_pending"]=json!(true);
        assert!(!p.handoff_online_clean());
        p.state.lock().unwrap()["command_pending"]=json!(false);
        p.owned=true;assert!(!p.handoff_online_clean());p.owned=false;
        p.state.lock().unwrap()["muted"]=json!(true);
        assert!(!p.handoff_online_clean());
        p.state.lock().unwrap()["muted"]=json!(false);
        p.volume_at=Some(Instant::now()-Duration::from_secs(6));
        assert!(!p.handoff_online_clean());
        p.volume_at=Some(Instant::now());
        p.state.lock().unwrap()["ad_active"]=json!(true);
        assert!(!p.handoff_online_clean());
    }
    #[test]
    fn transport_trial_audio_expiry_requires_complete_unmuted_sample_and_no_later_write() {
        let mut p=player();
        let group=super::super::teardown_trial::TaskGroup::new(1);
        p.attach_trial_metadata(group.clone());
        p.owned=true;
        p.restore_until=Some(Instant::now()-Duration::from_secs(1));
        p.expire_restore();
        p.reset();
        assert!(!p.owned);
        assert!(!p.handoff_trial_clean());
        p.event("onVolumeChanged",&json!({"muted":false}));
        p.reset();
        assert!(!p.handoff_trial_clean());
        p.event("onVolumeChanged",&json!({"muted":false,"volume":31}));
        p.reset();
        assert!(p.handoff_trial_clean());
        group.note_write();
        assert!(!p.handoff_trial_clean());
    }
    #[test]
    fn transport_trial_metadata_reset_retains_task_until_join() {
        let mut p=player();
        let group=super::super::teardown_trial::TaskGroup::new(1);
        p.attach_trial_metadata(group.clone());
        let (tx,rx)=mpsc::channel();
        let (finish,wait)=mpsc::channel();
        let (started,seen)=mpsc::channel();
        p.lookup=Some(rx);
        let token=group.spawn("metadata-without-network",move |stop|{
            started.send(()).unwrap();
            wait.recv().unwrap();
            assert!(stop.stopped());
            assert!(tx.send(LookupReply::Segments(0,"stale".into(),json!([]),"empty",Some(0))).is_err());
        }).unwrap();
        p.trial_metadata_task=Some(token.clone());
        seen.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!p.handoff_trial_clean());
        p.reset();
        assert!(p.lookup.is_none());
        assert!(token.stopped());
        assert!(!p.handoff_trial_clean());
        finish.send(()).unwrap();
        let deadline=Instant::now()+Duration::from_secs(2);
        while !token.joined() {
            group.reap_finished();assert!(Instant::now()<deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(p.handoff_trial_clean());
    }
    #[test]
    fn skip_only_when_enabled() {
        let mut p = player();
        p.event(
            "adPlaying",
            &json!({"isSkippable":"true","isSkipEnabled":"false"}),
        );
        assert!(p.tick().is_none());
        p.event(
            "onAdStateChange",
            &json!({"adState":"1","isSkipEnabled":"true"}),
        );
        assert_eq!(p.tick().unwrap().0, "skipAd");
        assert!(p.tick().is_none());
        p.event("onAdStateChange", &json!({"adState":1082}));
        assert!(!p.in_ad());
        assert!(p.tick().is_none());
    }
    #[test]
    fn respect_mute() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":23,"muted":"true"}));
        p.event("adPlaying", &json!({"adVideoId":"01234567890"}));
        assert!(p.tick().is_none());
        p.event("onAdStateChange", &json!({"adState":0}));
        p.event("nowPlaying", &json!({"state":1}));
        assert!(p.tick().is_none())
    }
    #[test]
    fn mute_and_restore() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":23,"muted":"false"}));
        p.event("adPlaying", &json!({"adVideoId":"01234567890"}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume":23,"muted":true}));
        p.event("onAdStateChange", &json!({"adState":0}));
        p.event("nowPlaying", &json!({"state":1}));

        assert_eq!(p.tick().unwrap().1["muted"], false)
    }
    fn interrupted_ad() -> Player {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":33,"muted":false}));
        p.event("adPlaying", &json!({"isSkippable":false}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume":33,"muted":true}));
        p.reset();
        p.reset();
        p
    }
    #[test]
    fn reconnect_restores_only_after_fresh_volume_and_content() {
        let mut p = interrupted_ad();
        assert!(p.awaiting_volume());
        p.event("onVolumeChanged", &json!({"volume":24,"muted":true}));
        assert!(p.tick().is_none());
        p.event("nowPlaying", &json!({"state":1,"currentTime":13}));
        assert_eq!(p.tick().unwrap().1, json!({"volume":24,"muted":false}));
        p.event("onVolumeChanged", &json!({"volume":24,"muted":false}));
        assert!(!p.owned);
        assert!(p.tick().is_none());
    }
    #[test]
    fn expired_or_manual_mute_is_not_overridden() {
        let mut p = interrupted_ad();
        p.restore_until = Some(Instant::now());
        p.event("onVolumeChanged", &json!({"volume":33,"muted":true}));
        p.event("nowPlaying", &json!({"state":1}));
        assert!(p.tick().is_none());
        assert!(!p.owned);
        let mut p = interrupted_ad();
        p.event("onVolumeChanged", &json!({"volume":33,"muted":true}));
        p.state.lock().unwrap()["command_pending"] = json!(true);
        assert!(p.manual(json!({"action":"mute","value":1})).is_some());
        p.reset();
        p.event("onVolumeChanged", &json!({"volume":33,"muted":true}));
        p.event("nowPlaying", &json!({"state":1}));
        assert!(p.tick().is_none());
    }
    #[test]
    fn stale_command_ticket_cannot_execute_or_clear_new_pending() {
        let mut p=player();
        {
            let mut s=p.state.lock().unwrap();
            s["command_pending"]=json!(true);
            s["command_status"]=json!("pending");
            s["_command_ticket"]=json!("new");
        }
        assert!(p.manual(json!({"action":"play","_command_ticket":"old"})).is_none());
        assert_eq!(p.state.lock().unwrap()["command_pending"],true);
        assert_eq!(p.state.lock().unwrap()["command_status"],"pending");
    }
    #[test]
    fn delayed_volume_does_not_cancel_restore() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":23,"muted":false}));
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume":23,"muted":false}));
        p.event("onVolumeChanged", &json!({"volume":23,"muted":true}));
        p.event("onAdStateChange", &json!({"adState":0}));
        p.event("nowPlaying", &json!({"state":1}));
        assert_eq!(p.tick().unwrap().1["muted"], false);
    }
    #[test]
    fn short_ad_during_navigation() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":50,"muted":false}));
        {
            let mut s = p.state.lock().unwrap();
            s["command_pending"] = json!(true);
            s["command_action"] = json!("next");
        }
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume":50,"muted":true}));
        p.event("onAdStateChange", &json!({"adState":0}));
        p.event("nowPlaying", &json!({"state":1}));
        assert_eq!(p.tick().unwrap().1["muted"], false);
        p.event("onVolumeChanged", &json!({"volume":50,"muted":false}));
        let s = p.state.lock().unwrap();
        assert!(s["ad_mute_ms"].is_number());
        assert!(s["ad_restore_ms"].is_number());
    }
    #[test]
    fn request_missing_volume_during_ad() {
        let mut p = player();
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        assert!(p.awaiting_volume());
        assert!(p.tick().is_none());
        p.event("onVolumeChanged", &json!({"volume":50,"muted":true}));
        assert!(!p.awaiting_volume());
        assert!(p.tick().is_none());
    }
    #[test]
    fn respect_pending_volume_command() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":50,"muted":false}));
        {
            let mut s = p.state.lock().unwrap();
            s["command_pending"] = json!(true);
            s["command_action"] = json!("mute");
        }
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        assert!(p.tick().is_none());
    }
    #[test]
    fn quick_retry_does_not_repeat_after_confirmation() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":24,"muted":false}));
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        assert!(p.tick().is_none());
        p.last_mute_at = Some(Instant::now() - Duration::from_millis(900));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume":24,"muted":true}));
        assert!(!p.audio_waiting());
        assert!(p.tick().is_none());
        let s = p.state.lock().unwrap();
        assert_eq!(s["ad_mute_attempts"], 2);
        assert!(s["ad_dispatch_ms"].is_number());
    }
    #[test]
    fn early_navigation_confirmation_survives_http_completion() {
        let mut p = player();
        p.event(
            "nowPlaying",
            &json!({"videoId":"abcdefghijk","state":1,"hasNext":true}),
        );
        p.state.lock().unwrap()["command_pending"] = json!(true);
        assert!(p.manual(json!({"action":"next"})).is_some());
        p.event("nowPlaying", &json!({"videoId":"abcdefghij2","state":1}));
        p.delivered(true);
        assert_eq!(p.state.lock().unwrap()["command_status"], "sent");
    }
    #[test]
    fn late_mute_ack_after_ad_still_restores() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":24,"muted":false}));
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onAdStateChange", &json!({"adState":0}));
        p.event("nowPlaying", &json!({"state":1}));
        p.event("onVolumeChanged", &json!({"volume":24,"muted":false}));
        p.event("onVolumeChanged", &json!({"volume":24,"muted":true}));
        assert_eq!(p.tick().unwrap().1["muted"], false)
    }
    #[test]
    fn retries_are_bounded() {
        let mut p = player();
        p.event("onVolumeChanged", &json!({"volume":24,"muted":false}));
        p.event("adPlaying", &json!({"isSkipEnabled":false}));
        for _ in 0..3 {
            assert_eq!(p.tick().unwrap().1["muted"], true);
            p.last_mute_at = Some(Instant::now() - Duration::from_secs(1));
        }
        assert!(p.tick().is_none());
    }
    #[test]
    fn navigation() {
        let mut p = player();
        p.event("playlistModified", &json!({"videoId":"abcdefghijk"}));
        p.event(
            "hasPreviousNextChanged",
            &json!({"hasNext":"true","hasPrevious":"true"}),
        );
        p.event("nowPlaying", &json!({"videoId":"abcdefghijk","state":"1"}));
        for op in ["next", "previous"] {
            assert_eq!(
                command(&p.state.lock().unwrap(), &json!({"action":op}))
                    .unwrap()
                    .0,
                op
            )
        }
        p.reset();
        assert!(command(&p.state.lock().unwrap(), &json!({"action":"next"})).is_err())
    }
    #[test] fn diagnostic_segment_malformed_is_not_empty(){
        assert!(segment_items(&json!({"bad":true}),"fixture").is_err());
        assert!(segment_items(&json!([{"videoID":"fixture"}]),"fixture").is_err());
        assert!(segment_items(&json!([]),"fixture").unwrap().is_none());
        assert!(segment_items(&json!([{"videoID":"fixture","segments":[]}]),"fixture").unwrap().unwrap().is_empty());
    }
    #[test] fn manual_debug_outcomes_are_not_transport_assumptions(){
        for expected in ["receiver_confirmed","confirmation_timeout","confirmation_unverified","transport_failed","session_reset"]{
            let mut p=player();p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
            let h=p.debug_handle();h.lock().unwrap().start().unwrap();
            {let mut s=p.state.lock().unwrap();s["command_pending"]=json!(true);s["command_action"]=json!("pause");}
            assert!(p.manual(json!({"action":"pause"})).is_some());
            match expected{
                "receiver_confirmed"=>{p.delivered(true);assert_eq!(h.lock().unwrap().read()["records"].as_array().unwrap().len(),1);p.event("onStateChange",&json!({"state":2}));},
                "confirmation_timeout"=>{p.pending.as_mut().unwrap().3=Instant::now()-Duration::from_secs(8);p.confirm("",&Value::Null);},
                "confirmation_unverified"=>{p.invalidate_command_timing();p.event("onStateChange",&json!({"state":2}));},
                "transport_failed"=>p.delivered(false),
                _=>p.reset(),
            }
            let out=h.lock().unwrap().read();let phases=out["records"].as_array().unwrap().iter().filter(|r|r["event"]=="manual_control").map(|r|r["fields"][1]["value"].as_str().unwrap()).collect::<Vec<_>>();
            assert_eq!(phases,vec!["dispatch_ready",expected]);assert!(!out.to_string().contains("abcdefghijk"));
        }
    }
    #[test] fn diagnostic_matching_only_and_epoch_reset(){
        let mut p=player();p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.state.lock().unwrap()["command_pending"]=json!(true);assert!(p.manual(json!({"action":"pause"})).is_some());
        p.event("onStateChange",&json!({"state":1}));assert!(p.state.lock().unwrap()["command_confirm_ms"].is_null());
        p.event("onStateChange",&json!({"state":2}));assert!(p.state.lock().unwrap()["command_confirm_ms"].is_u64());
        p.invalidate_command_timing();assert!(p.state.lock().unwrap()["command_confirm_ms"].is_null());
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.state.lock().unwrap()["command_pending"]=json!(true);assert!(p.manual(json!({"action":"seek","value":30})).is_some());
        p.event("onStateChange",&json!({"state":1,"currentTime":30}));assert!(p.state.lock().unwrap()["seek_confirm_ms"].is_u64());
        p.reset();assert!(p.state.lock().unwrap()["seek_confirm_ms"].is_null());
    }
    #[test] fn diagnostic_ad_skip_explicit_only(){
        for (code,failed,measured) in [(0,false,false),(1082,false,true),(1082,true,false)] {
            let mut p=player();p.event("adPlaying",&json!({"isSkipEnabled":true}));assert_eq!(p.tick().unwrap().0,"skipAd");
            if failed{p.auto_command_failed("auto");}
            p.event("onAdStateChange",&json!({"adState":code}));assert_eq!(p.state.lock().unwrap()["ad_skip_confirm_ms"].is_u64(),measured);
        }
    }
    #[test]
    fn whitelist_unknown_or_fetch_failure_stays_retryable() {
        let allow=vec![json!({"id":"UCfixturewhitelist"})];
        let segments=json!([{"start":10,"end":30}]);
        for (data,status,channel) in [
            (Value::Null,"failed","UCfixturewhitelist"),
            (segments.clone(),"ready",""),
            (json!([]),"empty",""),
        ] {
            let (data,status)=channel_gate(data,status,&allow,channel);
            assert!(data.is_null());
            assert_eq!(status,"failed");
            // Exercise the real bounded retry path with a synthetic
            // completed lookup; no actual network work is started.
            let mut p=player();
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
            p.tick();
            let key=p.lookup_diag_key.clone();
            let(tx,rx)=mpsc::channel();
            p.lookup=Some(rx);p.lookup_key=key.clone();
            tx.send(LookupReply::Segments(p.lookup_generation,key,data,status,Some(13))).unwrap();
            p.tick();
            assert!(p.lookup_key.is_empty());
            assert!(p.retry>Instant::now());
            let s=p.state.lock().unwrap();
            assert_eq!(s["segment_fetch_status"],"failed");
            assert_eq!(s["segments"],json!([]));
        }
        let (data,status)=channel_gate(segments.clone(),"ready",&allow,"UCfixturewhitelist");
        assert_eq!(data,json!([]));assert_eq!(status,"disabled");
        let (data,status)=channel_gate(segments.clone(),"ready",&allow,"UCdifferent");
        assert_eq!(data,segments);assert_eq!(status,"ready");
    }
    #[test]
    fn queue_mutations_require_unique_target_and_current_where_needed() {
        let state=json!({"queue_complete":true,"position_known":true,"position":12,
            "video_id":"abcdefghijk","queue":["abcdefghijk","01234567890","01234567891"]});
        assert!(command(&state,&json!({"action":"queue_remove","text":"01234567899"})).is_err());
        assert!(command(&state,&json!({"action":"queue_remove","text":"abcdefghijk"})).is_err());
        assert!(command(&state,&json!({"action":"queue_remove","text":"01234567890"})).is_ok());
        assert!(command(&state,&json!({"action":"queue_move","text":"01234567890","value":1})).is_ok());
        let mut duplicate=state.clone();
        duplicate["queue"]=json!(["abcdefghijk","01234567890","abcdefghijk","01234567891"]);
        assert!(command(&duplicate,&json!({"action":"queue_move","text":"01234567890","value":1})).is_err());
        assert!(command(&duplicate,&json!({"action":"queue_next","text":"01234567899"})).is_err());
        duplicate["queue"]=json!(["abcdefghijk","01234567890","01234567890"]);
        assert!(command(&duplicate,&json!({"action":"queue_remove","text":"01234567890"})).is_err());
    }
    #[test]
    fn malformed_queue_frame_cannot_confirm_from_cached_result() {
        let mut p=player();
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,
            "videoIds":["abcdefghijk","01234567890"]}));
        p.state.lock().unwrap()["command_pending"]=json!(true);
        assert!(p.manual(json!({"action":"queue_remove","text":"01234567890"})).is_some());
        // A stale cached list could already look like the desired result.
        p.state.lock().unwrap()["queue"]=json!(["abcdefghijk"]);
        p.event("nowPlaying",&json!({"state":1,"videoIds":[42]}));
        {
            let s=p.state.lock().unwrap();
            assert_eq!(s["queue_complete"],false);
            assert!(s["command_confirm_ms"].is_null());
            assert_eq!(s["command_pending"],true);
        }
        p.event("nowPlaying",&json!({"state":1,"videoIds":["abcdefghijk"]}));
        let s=p.state.lock().unwrap();
        assert_eq!(s["command_pending"],false);
        assert_eq!(s["command_status"],"sent");
        assert!(s["command_confirm_ms"].is_u64());
    }
    #[test]
    fn queue_confirmation_requires_actual_changed_list_and_baseline() {
        for action in ["queue_add","queue_next"] {
            let mut p=player();
            // Existing requested video in queue must not by itself be
            // mistaken for a new addition/next insertion.
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,
                "videoIds":["abcdefghijk","01234567890"]}));
            p.state.lock().unwrap()["command_pending"]=json!(true);
            assert!(p.manual(json!({"action":action,"text":"01234567890"})).is_some());
            p.event("nowPlaying",&json!({"state":1,"videoIds":["abcdefghijk","01234567890"]}));
            assert_eq!(p.state.lock().unwrap()["command_pending"],true);
            p.event("nowPlaying",&json!({"state":1,"videoIds":["abcdefghijk","01234567890","01234567890"]}));
            assert_eq!(p.state.lock().unwrap()["command_status"],"sent");
        }
        let mut p=player();
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1}));
        p.state.lock().unwrap()["command_pending"]=json!(true);
        assert!(p.manual(json!({"action":"queue_add","text":"01234567890"})).is_some());
        p.event("nowPlaying",&json!({"state":1,"videoIds":["abcdefghijk","01234567890"]}));
        assert_eq!(p.state.lock().unwrap()["command_pending"],true);
        assert!(p.state.lock().unwrap()["command_confirm_ms"].is_null());
    }
    #[test]
    fn old_prefetch_flag_and_receiver_next_queue_do_not_fetch_unseen_metadata(){
        let mut p=Player::new(Arc::new(Mutex::new(json!({}))),PathBuf::from("/nonexistent/sbtv-foreground-cache-test"),json!({"prefetch_video_metadata":true}),0.).unwrap();
        p.reset();p.retry=Instant::now()+Duration::from_secs(300);ready_playback(&mut p);
        p.event("autoplayUpNext",&json!({"videoId":"01234567890"}));
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60,"videoIds":["ABCDEFGHIJK","abcdefghijk","01234567890"]}));
        let tx=p.title.test_pending();
        tx.send(super::super::title_metadata::Reply(json!({"title":"Current"}),4)).unwrap_or_else(|_|panic!("foreground fixture"));
        {let state=p.state.clone();let mut s=state.lock().unwrap();p.refresh_display_title("abcdefghijk",&mut s);assert_eq!(s["title"],"Current");}
        p.refresh_statistics();
        {let s=p.state.lock().unwrap();assert_eq!(s["up_next"],"01234567890");assert_eq!(s["queue_complete"],true);assert!(s.get("title_prefetch_diagnostics").is_none());assert!(s.get("title_queue_context_diagnostics").is_none());}
        assert!(!p.title.busy(),"no speculative job on legacy flag or actual queue");
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":1,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title"],"","unseen Next requires foreground");
        let tx=p.title.test_pending();tx.send(super::super::title_metadata::Reply(json!({"title":"Next"}),5)).unwrap_or_else(|_|panic!("foreground fixture"));
        {let state=p.state.clone();let mut s=state.lock().unwrap();p.refresh_display_title("01234567890",&mut s);assert_eq!(s["title"],"Next");}
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":1,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title"],"Current");
        p.disconnect("network_error");assert_eq!(p.state.lock().unwrap()["title"],"");
    }
    #[test]
    fn real_upnext_event_can_seed_exact_next_only_without_queue_inference(){
        let mut p=player();ready_playback(&mut p);
        let tx=p.title.test_pending();
        tx.send(super::super::title_metadata::Reply(json!({"title":"Current"}),4)).unwrap_or_else(|_|panic!("foreground fixture"));
        {let state=p.state.clone();let mut s=state.lock().unwrap();p.refresh_display_title("abcdefghijk",&mut s);assert_eq!(s["title"],"Current");}
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60,"videoIds":["abcdefghijk","01234567890"]}));
        assert!(p.title.test_next_pending().is_none(),"queue alone never admits");
        p.event("autoplayUpNext",&json!({"videoId":"01234567890"}));
        let tx=p.title.test_next_pending().expect("actual receiver event");
        tx.send(super::super::title_metadata::Reply(json!({"title":"Next"}),4)).unwrap_or_else(|_|panic!("optional fixture"));
        {let state=p.state.clone();let mut s=state.lock().unwrap();p.refresh_display_title("abcdefghijk",&mut s);assert_eq!(s["title"],"Current");}
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":1,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title"],"Next");
    }
    #[test]
    fn volume_only_reconnect_does_not_fetch_stale_public_title(){
        let mut p=player();ready_playback(&mut p);
        let tx=p.title.test_pending();
        tx.send(super::super::title_metadata::Reply(json!({"title":"Old"}),4)).unwrap_or_else(|_|panic!("foreground fixture"));
        {let state=p.state.clone();let mut s=state.lock().unwrap();p.refresh_display_title("abcdefghijk",&mut s);assert_eq!(s["title"],"Old");}
        p.disconnect("network_error");
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
        {let state=p.state.clone();let mut s=state.lock().unwrap();
            assert_eq!(s["connection"],"connected");assert_eq!(s["video_id"],"abcdefghijk");
            p.refresh_display_title("abcdefghijk",&mut s);
            assert_eq!(s["title"],"");assert!(s["title_fetch_status"].is_null());
        }
        assert!(!p.title.busy());
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        assert_eq!(p.state.lock().unwrap()["title_fetch_status"],"queued");
        let tx=p.title.test_pending();tx.send(super::super::title_metadata::Reply(json!({"title":"New"}),4)).unwrap_or_else(|_|panic!("foreground fixture"));
        {let state=p.state.clone();let mut s=state.lock().unwrap();p.refresh_display_title("abcdefghijk",&mut s);assert_eq!(s["title"],"New");}
    }
    #[test]
    fn segment_result_is_usable_before_optional_metadata_and_survives_its_failure() {
        for metadata_succeeds in [false,true] {
            let mut p=player();
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
            p.tick();
            let key=p.lookup_diag_key.clone();
            let generation=p.lookup_generation;
            let(tx,rx)=mpsc::channel();
            p.lookup=Some(rx);p.lookup_key=key.clone();
            tx.send(LookupReply::Segments(generation,key.clone(),json!([{"start":10,"end":30}]),"ready",Some(13))).unwrap();
            let title=p.title.test_pending();
            // The optional metadata has not even been delivered yet.
            let (cmd,args)=p.tick().unwrap();
            assert_eq!(cmd,"seekTo");assert_eq!(args["newTime"],30.);
            assert!(p.lookup.is_none());
            assert_eq!(p.state.lock().unwrap()["segment_fetch_status"],"ready");
            if metadata_succeeds {
                assert!(title.send(super::super::title_metadata::Reply(json!({"title":"fixture title","author_name":"fixture channel"}),5)).is_ok());
            }
            drop(title);drop(tx);p.tick();
            assert!(p.lookup.is_none());
            let s=p.state.lock().unwrap();
            assert_eq!(s["segment_fetch_status"],"ready");
            assert_eq!(s["segments"],json!([{"start":10,"end":30}]));
            if metadata_succeeds {assert_eq!(s["title"],"fixture title");}
        }
    }
    #[test]
    fn title_is_usable_while_segment_lookup_waits_or_retries(){
        let mut p=player(); // test fixture prevents any segment network work
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.tick();let key=p.lookup_diag_key.clone();let generation=p.lookup_generation;
        let(tx,rx)=mpsc::channel();p.lookup=Some(rx);p.lookup_key=key.clone();
        let title=p.title.test_pending();
        assert!(title.send(super::super::title_metadata::Reply(json!({"title":"First"}),5)).is_ok());
        assert!(p.tick().is_none());
        assert_eq!(p.state.lock().unwrap()["title"],"First");
        assert!(p.lookup.is_some(),"segment worker still pending");
        tx.send(LookupReply::Segments(generation,key,Value::Null,"failed",Some(13))).unwrap();
        assert!(p.tick().is_none());assert!(p.retry>Instant::now());
        assert_eq!(p.state.lock().unwrap()["segment_fetch_status"],"failed");
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":12,"duration":60}));
        let next=p.title.test_pending();
        assert!(next.send(super::super::title_metadata::Reply(json!({"title":"Second"}),4)).is_ok());
        assert!(p.tick().is_none());assert!(p.retry>Instant::now()&&p.lookup.is_none());
        let s=p.state.lock().unwrap();assert_eq!(s["title"],"Second");assert_eq!(s["title_fetch_status"],"ready");
    }
    #[test]
    fn stale_optional_metadata_never_overwrites_new_video_or_segment_state() {
        let mut p=player();
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.tick();let key=p.lookup_diag_key.clone();let generation=p.lookup_generation;
        let(tx,rx)=mpsc::channel();p.lookup=Some(rx);p.lookup_key=key.clone();
        tx.send(LookupReply::Segments(generation,key.clone(),json!([]),"empty",Some(13))).unwrap();
        p.tick();assert!(p.lookup.is_none());
        let title=p.title.test_pending();
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":12,"duration":60}));
        assert!(title.send(super::super::title_metadata::Reply(json!({"title":"old title","author_name":"old channel"}),5)).is_err());
        p.tick();assert!(p.lookup.is_none());
        let s=p.state.lock().unwrap();
        assert_eq!(s["video_id"],"01234567890");assert_ne!(s["title"],"old title");
        assert_ne!(s["segment_fetch_status"],"empty");
    }
    #[test]
    fn optional_metadata_receiver_still_blocks_handoff_until_drained() {
        let mut p=player();
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
        p.tick();let key=p.lookup_diag_key.clone();let generation=p.lookup_generation;
        let(tx,rx)=mpsc::channel();p.lookup=Some(rx);p.lookup_key=key.clone();
        tx.send(LookupReply::Segments(generation,key.clone(),json!([]),"empty",Some(13))).unwrap();
        let title=p.title.test_pending();
        p.tick();assert!(p.lookup.is_none());assert!(!p.handoff_online_candidate());
        assert!(title.send(super::super::title_metadata::Reply(json!({}),5)).is_ok());
        p.tick();assert!(p.lookup.is_none());assert!(p.handoff_online_candidate());
    }
    #[test] fn diagnostic_segment_status_generation_and_backoff(){
        let mut p=player();p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.tick();let key=p.lookup_diag_key.clone();assert!(!key.is_empty());
        let (tx,rx)=mpsc::channel();p.lookup=Some(rx);p.lookup_key=key.clone();tx.send(LookupReply::Segments(p.lookup_generation,key.clone(),Value::Null,"failed",Some(13))).unwrap();
        p.tick();assert_eq!(p.state.lock().unwrap()["segment_fetch_status"],"failed");assert_eq!(p.state.lock().unwrap()["segment_fetch_ms"],13);
        p.tick();assert_eq!(p.state.lock().unwrap()["segment_fetch_status"],"failed");
        let (tx,rx)=mpsc::channel();p.lookup=Some(rx);p.lookup_key=key.clone();tx.send(LookupReply::Segments(p.lookup_generation.wrapping_sub(1),key,json!([]),"empty",Some(0))).unwrap();
        p.tick();assert_ne!(p.state.lock().unwrap()["segment_fetch_status"],"empty");
        p.reset();assert!(p.state.lock().unwrap()["segment_fetch_ms"].is_null());
    }
    #[test] fn diagnostic_failed_timed_out_or_old_epoch_not_measured(){
        for scenario in 0..3 {
            let mut p=player();p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
            p.state.lock().unwrap()["command_pending"]=json!(true);assert!(p.manual(json!({"action":"seek","value":30})).is_some());
            match scenario {0=>p.delivered(false),1=>{p.pending.as_mut().unwrap().3=Instant::now()-Duration::from_secs(8);p.confirm("",&Value::Null);},_=>p.invalidate_command_timing()}
            p.event("onStateChange",&json!({"state":1,"currentTime":30}));let s=p.state.lock().unwrap();assert!(s["command_confirm_ms"].is_null());assert!(s["seek_confirm_ms"].is_null());
        }
        let mut p=player();p.event("adPlaying",&json!({"isSkipEnabled":true}));assert_eq!(p.tick().unwrap().0,"skipAd");
        p.ad.as_mut().unwrap().skip_measure_at=Some(Instant::now()-Duration::from_secs(8));p.event("onAdStateChange",&json!({"adState":1082}));assert!(p.state.lock().unwrap()["ad_skip_confirm_ms"].is_null());
        let mut p=player();p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.lookup_key="abcdefghijk:sponsor:1:\"1\"".into();p.state.lock().unwrap()["segments"]=json!([{"start":10,"end":30}]);
        assert_eq!(p.tick().unwrap().0,"seekTo");p.invalidate_command_timing();p.event("onStateChange",&json!({"state":1,"currentTime":30}));assert!(p.state.lock().unwrap()["seek_confirm_ms"].is_null());
    }
    #[test]
    fn mark_only_never_triggers_auto_seek_but_manual_skip_is_available() {
        let mut p=player();
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}));
        p.lookup_key="abcdefghijk:sponsor:1:\"1\"".into();
        p.state.lock().unwrap()["segments"]=json!([{"start":10,"end":30,"mode":"mark"}]);
        assert!(p.tick().is_none_or(|cmd|cmd.0!="seekTo"));
        let s=p.state.lock().unwrap();
        assert_eq!(command(&s,&json!({"action":"skip_segment","value":0})).unwrap().1["newTime"],30.);
        assert!(p.seek.is_none());
    }
    // Exercise exact-video response extraction, existing merge policy and
    // generation-checked lookup delivery without requesting an actual API.
    fn duration_response_fixture(rows:Vec<Value>,duration:f64)->(Player,Option<(String,Value)>){
        let mut p=player(); // segment retry deliberately deferred by fixture
        let id="abcdefghijk";
        p.event("nowPlaying",&json!({"videoId":id,"state":1,"currentTime":12,"duration":duration}));
        let title=p.title.test_pending(); // hold optional title worker offline
        assert!(p.tick().is_none());
        let key=p.lookup_diag_key.clone();
        let generation=p.lookup_generation;
        let data=json!([{"videoID":"01234567890","segments":[]},{"videoID":id,"segments":rows}]);
        let items=segment_items(&data,id).unwrap().unwrap();
        let plan=segment_modes::Plan::from_policy(&p.state.lock().unwrap()["policy_overrides"]);
        let rows=segment_modes::source_rows(&plan,items);
        let(tx,rx)=mpsc::channel();p.lookup=Some(rx);p.lookup_key=key.clone();
        tx.send(LookupReply::Source(generation,key,rows,1.,Some(1))).unwrap();
        let action=p.tick();
        drop(title);drop(tx);
        (p,action)
    }
    #[test]
    fn segment_submission_duration_mismatch_cannot_trigger_auto_seek(){
        for submitted in [Value::Null,json!(0),json!(89.),json!(91.)] {
            let mut row=json!({"category":"sponsor","segment":[10.,20.],"UUID":"fixture","actionType":"skip"});
            if !submitted.is_null(){row["videoDuration"]=submitted;}
            let(_,action)=duration_response_fixture(vec![row],90.);
            assert_eq!(action,Some(("seekTo".into(),json!({"newTime":20.}))),"unknown or within one-second duration tolerance must remain eligible");
        }
        let row=json!({"category":"sponsor","segment":[10.,20.],"UUID":"stale","actionType":"skip","videoDuration":120.});
        let(_,action)=duration_response_fixture(vec![row],90.);
        assert!(action.is_none(),"same video ID but stale submission duration must not authorize seek: {action:?}");
    }
    #[test]
    fn segment_duration_mismatch_cannot_extend_valid_overlap(){
        let valid=json!({"category":"sponsor","segment":[10.,14.],"UUID":"valid","actionType":"skip","videoDuration":90.});
        let stale=json!({"category":"sponsor","segment":[13.,20.],"UUID":"stale","actionType":"skip","videoDuration":120.});
        let(_,action)=duration_response_fixture(vec![valid,stale],90.);
        assert_eq!(action,Some(("seekTo".into(),json!({"newTime":14.}))),"stale source interval must not extend a valid automatic interval");
    }
    #[test]
    fn segment_duration_late_sample_and_same_id_edit_reproject_without_lookup(){
        let row=json!({"category":"sponsor","segment":[10.,20.],"UUID":"old","actionType":"skip","videoDuration":120.});
        let(mut p,action)=duration_response_fixture(vec![row],0.);
        assert!(action.is_none());assert_eq!(p.segment_duration,None);
        {let s=p.state.lock().unwrap();assert_eq!(s["segments"][0]["end"],20.);}
        let gen=p.lookup_generation;let key=p.lookup_key.clone();
        p.event("onStateChange",&json!({"state":1,"currentTime":12,"duration":90.})); // no exact ID
        assert_eq!(p.segment_duration,None);
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":90.}));
        {let s=p.state.lock().unwrap();assert_eq!(s["segments"],json!([]));assert_eq!(s["segment_fetch_status"],"empty");
            assert!(command(&s,&json!({"action":"skip_segment","value":0})).is_err());}
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":0.}));
        assert_eq!(p.segment_duration,Some(90.));assert_eq!(p.state.lock().unwrap()["segments"],json!([]));
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":119.}));
        {let s=p.state.lock().unwrap();assert_eq!(s["segments"][0]["UUID"],json!(["old"]));assert_eq!(s["segment_fetch_status"],"ready");}
        assert_eq!(p.lookup_generation,gen);assert_eq!(p.lookup_key,key);assert!(p.lookup.is_none());
        p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":2,"duration":90.}));
        assert!(p.segment_source.is_none());assert_eq!(p.segment_duration,Some(90.));
        assert_eq!(p.state.lock().unwrap()["segments"],json!([]));
        p.disconnect("network_error");assert_eq!(p.segment_duration,None);
    }
    #[test]
    fn queued_manual_segment_index_cannot_change_target_after_duration_update(){
        let row=json!({"category":"sponsor","segment":[10.,20.],"UUID":"old","actionType":"skip","videoDuration":120.});
        let valid=json!({"category":"sponsor","segment":[10.,14.],"UUID":"new","actionType":"skip","videoDuration":90.});
        let(mut p,_)=duration_response_fixture(vec![row,valid],0.);
        // First confirmed duration makes only the old interval eligible.
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":120.}));
        {let mut s=p.state.lock().unwrap();s["position"]=json!(12.);s["command_pending"]=json!(true);
            s["_command_ticket"]=json!(1);s["command_action"]=json!("skip_segment");
            assert_eq!(command(&s,&json!({"action":"skip_segment","value":0})).unwrap().1["newTime"],20.);}
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":90.}));
        assert!(p.manual(json!({"action":"skip_segment","value":0,"_command_ticket":1,"_segment_target":["abcdefghijk",20.]})).is_none());
        let s=p.state.lock().unwrap();assert_eq!(s["command_status"],"failed");
        assert_eq!(s["segments"][0]["end"],14.);
        assert_eq!(command(&s,&json!({"action":"skip_segment","value":0})).unwrap().1["newTime"],14.);
    }
    #[test]
    fn duration_reprojection_does_not_republish_after_policy_epoch_change(){
        let row=json!({"category":"sponsor","segment":[10.,20.],"UUID":"old","actionType":"skip","videoDuration":120.});
        let(mut p,_)=duration_response_fixture(vec![row],90.);
        {let mut s=p.state.lock().unwrap();s["_segment_policy_epoch"]=json!(1);s["segments"]=json!([]);}
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":120.}));
        assert!(p.segment_source.is_none());assert_eq!(p.state.lock().unwrap()["segments"],json!([]));
    }
    #[test]
    fn segments_once() {
        let mut p = player();
        p.event(
            "nowPlaying",
            &json!({"videoId":"abcdefghijk","state":1,"currentTime":12,"duration":60}),
        );
        p.lookup_key = "abcdefghijk:sponsor:1:\"1\"".into();
        p.state.lock().unwrap()["segments"] = json!([{"start":10,"end":30}]);
        assert_eq!(p.tick().unwrap().1["newTime"], 30.);
        assert!(p.tick().is_none());
        p.event("onStateChange", &json!({"state":"1","currentTime":30}));
        assert!(p.seek.is_none());
        assert!(p.state.lock().unwrap()["seek_confirm_ms"].is_u64());
    }
    #[test]
    fn undo_with_positive_offset_waits_for_exact_bypass_landing() {
        let mut p=player();
        // Use the real automatic decision on a preloaded fixture, avoiding
        // metadata requests (player() already defers retry).
        p.offset=2.;
        p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":8.,"duration":60}));
        p.lookup_key="abcdefghijk:sponsor:1:\"1\"".into();
        p.state.lock().unwrap()["segments"]=json!([{"start":9.5,"end":30}]);
        assert_eq!(p.tick().unwrap().1["newTime"],30.);
        p.auto_seek_transport(true);
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":30.}));
        assert!(p.tick().is_none());
        assert_eq!(p.state.lock().unwrap()["undo_segment_available"],true);
        p.state.lock().unwrap()["command_pending"]=json!(true);
        let (cmd,args)=p.manual(json!({"action":"undo_segment"})).unwrap();
        assert_eq!(cmd,"seekTo");let target=num(&args["newTime"]).unwrap();
        assert!((8. .. 9.).contains(&target));
        // A successful transport does not confirm a return position. The
        // old +/-2s predicate falsely accepted this position and discarded
        // the bypass because it was earlier than target-0.5s.
        p.undo_return_transport(true);p.delivered(true);
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":target-1.}));
        assert_eq!(p.state.lock().unwrap()["command_pending"],true);
        assert!(p.state.lock().unwrap()["command_confirm_ms"].is_null());
        assert!(p.tick().is_none());
        p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":target}));
        assert_eq!(p.state.lock().unwrap()["command_pending"],false);
        assert_eq!(p.state.lock().unwrap()["command_status"],"sent");
        assert!(p.state.lock().unwrap()["command_confirm_ms"].is_u64());
        assert!(p.tick().is_none(),"the exact previously skipped segment must not be skipped again");
        assert_eq!(p.state.lock().unwrap()["undo_segment_available"],false);
    }
    #[test]
    fn undo_return_before_http_failure_keeps_verified_landing_but_error_first_does_not_confirm() {
        for receiver_first in [true,false] {
            let mut p=player();
            p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":12.,"duration":60}));
            p.lookup_key="abcdefghijk:sponsor:1:\"1\"".into();
            p.state.lock().unwrap()["segments"]=json!([{"start":10,"end":30}]);
            assert_eq!(p.tick().unwrap().1["newTime"],30.);p.auto_seek_transport(true);
            p.event("onStateChange",&json!({"videoId":"abcdefghijk","state":1,"currentTime":30.}));
            assert!(p.tick().is_none());assert_eq!(p.state.lock().unwrap()["undo_segment_available"],true);
            p.state.lock().unwrap()["command_pending"]=json!(true);
            let (cmd,args)=p.manual(json!({"action":"undo_segment"})).unwrap();assert_eq!(cmd,"seekTo");
            let target=num(&args["newTime"]).unwrap();
            let return_event=json!({"videoId":"abcdefghijk","state":1,"currentTime":target});
            if receiver_first {
                p.event("onStateChange",&return_event);
                assert_eq!(p.state.lock().unwrap()["command_status"],"sent");
                assert_eq!(p.state.lock().unwrap()["command_pending"],false);
                assert!(p.state.lock().unwrap()["command_confirm_ms"].is_u64());
            }
            // Same order as Lounge's Kind::ManualUndo result handling.
            p.undo_return_transport(false);p.delivered(false);
            if receiver_first {
                assert_eq!(p.state.lock().unwrap()["command_status"],"sent");
                assert!(p.state.lock().unwrap()["command_confirm_ms"].is_u64());
                assert!(p.tick().is_none(),"lost response after real landing must not immediately re-skip");
            }else{
                assert_eq!(p.state.lock().unwrap()["command_status"],"failed");
                assert!(p.state.lock().unwrap()["command_confirm_ms"].is_null());
                // An error without prior positive evidence remains failed;
                // a late position does not retroactively create a bypass.
                p.event("onStateChange",&return_event);
                assert_eq!(p.state.lock().unwrap()["command_status"],"failed");
                assert!(p.state.lock().unwrap()["command_confirm_ms"].is_null());
                assert!(!p.undo.bypasses(super::super::segment_undo::Epoch(p.lookup_generation),"abcdefghijk",target,10.,30.,super::super::segment_undo::now_ms()));
            }
            assert_eq!(p.state.lock().unwrap()["undo_segment_available"],false);
        }
    }
    #[test]
    fn passive() {
        let mut p = player();
        p.state.lock().unwrap()["policy_overrides"]["controller_mode"] = json!("passive");
        p.event("onAdStateChange", &json!({"isSkipEnabled":true}));
        assert!(p.tick().is_none());
    }
    #[test]
    fn reject_invalid() {
        let p = player();
        for bad in [
            json!({"action":"queue_add","text":"wrong"}),
            json!({"action":"seek","value":8}),
            json!({"action":"volume","value":123}),
            json!({"action":"skip_ad"}),
        ] {
            assert!(command(&p.state.lock().unwrap(), &bad).is_err())
        }
    }
}

#[cfg(test)]
#[test]
fn wait_for_video_change() {
    let state = Arc::new(Mutex::new(json!({"command_pending":true})));
    let mut p = Player::new(
        state.clone(),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )
    .unwrap();
    p.event(
        "nowPlaying",
        &json!({"videoId":"abcdefghijk","state":1,"hasNext":true}),
    );
    assert_eq!(p.manual(json!({"action":"next"})).unwrap().0, "next");
    p.delivered(true);
    p.event("nowPlaying", &json!({"videoId":"abcdefghijk","state":1}));
    assert_eq!(state.lock().unwrap()["command_pending"], true);
    p.event("nowPlaying", &json!({"videoId":"abcdefghij2","state":1}));
    assert_eq!(state.lock().unwrap()["command_status"], "sent");
}

#[cfg(test)]
#[test]
fn adaptive_probe_period() {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(state, PathBuf::from("/nonexistent/test"), json!({}), 0.).unwrap();
    // Disconnected/unproven probes fast (the old checking cadence),
    // without a third connection value.
    p.reset();
    assert_eq!(p.probe_period().as_secs(), 2);
    p.event("nowPlaying", &json!({"state":1,"currentTime":5}));
    assert_eq!(p.probe_period().as_secs(), 1);
    p.event("nowPlaying", &json!({"state":1,"currentTime":65}));
    assert_eq!(p.probe_period().as_secs(), 2);
    p.event("adPlaying", &json!({"isSkipEnabled":false}));
    assert_eq!(p.probe_period().as_secs(), 1);
}
#[cfg(test)]
#[test]
fn cached_stats_follow_policy() {
    let state = Arc::new(Mutex::new(json!({"policy_overrides":{"statistics":"1"}})));
    let mut p = Player::new(
        state.clone(),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )
    .unwrap();
    p.tick();
    assert_eq!(state.lock().unwrap()["segment_stats"]["ad_mutes"], 0);
    if statistics::utc_day().is_some(){assert_eq!(state.lock().unwrap()["period_stats"]["day"]["ad_mutes"],0);}
    state.lock().unwrap()["policy_overrides"]["statistics"] = json!("0");
    p.tick();
    assert!(state.lock().unwrap()["segment_stats"].is_null());
    assert!(state.lock().unwrap()["lifetime_stats"].is_null());
    assert!(state.lock().unwrap()["period_stats"].is_null());
}

#[cfg(test)]
#[test]
fn idle_screen_does_not_mask_stalled_playback() {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(state, PathBuf::from("/nonexistent/test"), json!({}), 0.).unwrap();
    p.reset();
    assert_eq!(p.signal_timeout(true), 7);
    p.event(
        "loungeStatus",
        &json!({"devices":[{"type":"LOUNGE_SCREEN"}]}),
    );
    assert_eq!(p.signal_timeout(true), 7);
    assert_eq!(p.signal_timeout(false), 15);
    assert!(!p.connected());
    p.reset();
    assert_eq!(p.signal_timeout(true), 7);
}

#[test]
fn first_ad_sample_is_preserved() {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(
        state.clone(),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )
    .unwrap();
    p.event("nowPlaying",&json!({"state":1,"adState":"1","adVideoId":"01234567890","adCurrentTime":"0.25","currentTime":90}));
    assert!(p.in_ad());
    p.event(
        "adPlaying",
        &json!({"videoId":"01234567890","currentTime":4}),
    );
    let s = state.lock().unwrap();
    assert_eq!(s["ad_first_position_ms"], 250);
    assert_eq!(s["ad_first_event"], "nowPlaying");
}
#[test]
fn no_mute_on_prefetch() {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(
        state.clone(),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )
    .unwrap();
    p.event(
        "nowPlaying",
        &json!({"state":1,"adVideoId":"01234567890","currentTime":50}),
    );
    assert!(!p.in_ad());
    p.event("onStateChange", &json!({"adState":"1081","currentTime":90}));
    assert!(p.in_ad());
    assert!(state.lock().unwrap()["ad_first_position_ms"].is_null());
}

#[test]
fn ad_snapshot_without_action() {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(
        state.clone(),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )
    .unwrap();
    p.event(
        "adPlaying",
        &json!({"adCurrentTime":2,"adDuration":30,"isSkippable":true}),
    );
    {
        let s = state.lock().unwrap();
        assert_eq!(s["ad_skip_at"], 5);
        assert_eq!(s["ad_skip_in"], 3);
        assert_eq!(s["ad_duration"], 30.);
    }
    p.event("onAdStateChange", &json!({"isSkipEnabled":true}));
    assert!(state.lock().unwrap()["ad_skip_at"].is_null());
    p.event("onAdStateChange", &json!({"adState":1082}));
    let s = state.lock().unwrap();
    assert_eq!(s["ad_duration"], 0);
    assert_eq!(s["ad_active"], false);
}
#[test]
fn short_ad_has_no_false_skip_marker() {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(
        state.clone(),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )
    .unwrap();
    p.event(
        "adPlaying",
        &json!({"adCurrentTime":6,"adDuration":4,"isSkippable":true}),
    );
    p.refresh_ad();
    let s = state.lock().unwrap();
    assert!(s["ad_skip_at"].is_null());
    assert_eq!(s["ad_position"], 4.);
}

#[cfg(test)]
fn auto_mute_player() -> Player {
    let s = Arc::new(Mutex::new(
        json!({"policy_overrides":{"controller_mode":"cooperative","skip_ads":"1","mute_ads":"1","skip_sponsorblock":"1","skip_categories":"sponsor","minimum_skip_length":"1"}}),
    ));
    let mut p = Player::new(s, PathBuf::from("/nonexistent/sbtv-test-stats"), json!({}), 0.).unwrap();
    p.reset();
    p.retry = Instant::now() + Duration::from_secs(300);
    p
}
#[cfg(test)]
pub(super) fn autoplay_fixture()->Player {
    let mut p=auto_mute_player();
    set_mode(&mut p,"off");
    // Real selector path, but seed the completed metadata key so this
    // fixture never starts a network lookup.
    let key={
        let mut s=p.state.lock().unwrap();
        s["connection"]=json!("connected");
        s["video_id"]=json!("abcdefghijk");
        s["autoplay"]=json!("DISABLED");
        s["playback"]=json!(1);
        s["mute_known"]=json!(true);s["muted"]=json!(false);s["volume"]=json!(42);
        s["policy_overrides"]["controller_mode"]=json!("standard");
        s["policy_overrides"]["auto_play"]=json!("1");
        s["policy_overrides"]["skip_sponsorblock"]=json!("0");
        let plan=segment_modes::Plan::from_policy(&s["policy_overrides"]);
        let mut key=format!("abcdefghijk:{}:1:{}",plan.fetch_categories(),s["policy_overrides"]["skip_sponsorblock"]);
        if s["policy_overrides"].get(segment_modes::KEY).is_some()||s.get("_segment_policy_epoch").is_some(){
            key.push_str(&format!(":{}:{}",plan.encode(),s["_segment_policy_epoch"].as_u64().unwrap_or(0)));
        }
        key
    };
    p.lookup_key=key.clone();p.lookup_diag_key=key;
    p.sample=Instant::now();
    p
}
#[test]
fn observed_speed_change_does_not_retroactively_scale_confirmed_sample(){
    for (old,new,expected) in [(1.,2.,14.),(2.,0.5,18.)]{
        let mut p=autoplay_fixture();
        p.pos=10.;
        {let mut s=p.state.lock().unwrap();s["position_known"]=json!(true);s["speed"]=json!(old);s["duration"]=json!(60);}
        p.sample=Instant::now()-Duration::from_secs(4);let confirmed=p.sample;
        p.event("onPlaybackSpeedChanged",&json!({"playbackSpeed":new}));
        p.tick();
        let s=p.state.lock().unwrap();let observed=s["position"].as_f64().unwrap();
        assert!(observed>=expected-0.01&&observed<expected+1., "rate {old} -> {new}: observed {observed}, expected boundary {expected}");
        assert_eq!(p.sample,confirmed,"speed notification is not a receiver position sample");
        assert_eq!(p.pos,10.);
    }
}
#[test]
fn rate_boundary_projection_keeps_sample_age_and_rebases_only_valid_playing(){
    let mut p=autoplay_fixture();let t=Instant::now()-Duration::from_secs(20);p.sample=t;p.pos=10.;
    let state=p.state.clone();let mut s=state.lock().unwrap();
    s["position_known"]=json!(true);s["speed"]=json!(1.);s["duration"]=json!(60);
    p.observe_speed(&mut s,&json!(2.),t+Duration::from_secs(4));
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(4)),Some(14.));
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(6)),Some(18.));
    p.observe_speed(&mut s,&json!(0.5),t+Duration::from_secs(6));
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(8)),Some(19.));
    let saved=p.speed_anchor;
    for invalid in [Value::Null,json!("NaN"),json!(0),json!(-1),json!({})]{
        p.observe_speed(&mut s,&invalid,t+Duration::from_secs(9));
        assert_eq!(s["speed"],0.5);assert_eq!(p.speed_anchor,saved);
    }
    assert_eq!(p.sample,t);assert_eq!(p.pos,10.);
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(15)),Some(10.));
    p.observe_speed(&mut s,&json!(1.5),t+Duration::from_secs(16));
    assert!(p.speed_anchor.is_none());assert_eq!(p.sample,t);
    s["playback"]=json!(2);p.observe_speed(&mut s,&json!(1.),t+Duration::from_secs(3));
    assert!(p.speed_anchor.is_none());assert_eq!(p.projected_position(&s,t+Duration::from_secs(4)),None);
    s["playback"]=json!(1);s["position_known"]=json!(false);
    p.observe_speed(&mut s,&json!(2.),t+Duration::from_secs(4));assert!(p.speed_anchor.is_none());
    s["position_known"]=json!(true);p.pending_video="other".into();
    p.observe_speed(&mut s,&json!(0.5),t+Duration::from_secs(4));assert!(p.speed_anchor.is_none());
    assert!(p.speed_projection_invalid);assert!(!s["position_known"].as_bool().unwrap());
}
#[test]
fn rate_projection_baseline_overflow_and_discontinuity(){
    let mut p=autoplay_fixture();let t=Instant::now()-Duration::from_secs(5);p.sample=t;p.pos=58.;
    let state=p.state.clone();let mut s=state.lock().unwrap();
    s["position_known"]=json!(true);s["speed"]=json!(1.);s["duration"]=json!(60);
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(4)),Some(62.)); // baseline not clamped
    p.observe_speed(&mut s,&json!(1e308),t+Duration::from_secs(1));
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(4)),None); // overflow is not end-of-video
    p.pending_video="other".into();
    p.observe_speed(&mut s,&json!(1.),t+Duration::from_secs(4));
    assert_eq!(p.projected_position(&s,t+Duration::from_secs(4)),None);
    assert_eq!(p.sample,t);assert_eq!(p.pos,58.);
    drop(s);
    p.pending_video.clear();
    p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":1,"currentTime":20.,"duration":60}));
    assert!(!p.speed_projection_invalid&&p.speed_anchor.is_none());assert_eq!(p.pos,20.);
    let confirmed=p.sample;
    {let state=p.state.clone();let mut s=state.lock().unwrap();
     p.observe_speed(&mut s,&json!(2.),confirmed+Duration::from_secs(1));assert!(p.speed_anchor.is_some());}
    p.event("onStateChange",&json!({"state":2}));
    assert!(p.speed_projection_invalid&&p.speed_anchor.is_none());assert_eq!(p.sample,confirmed);
    assert_eq!(p.state.lock().unwrap()["position_known"],false); // before tick/manual commands
    p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":2,"currentTime":-1.,"duration":60}));
    assert!(p.speed_projection_invalid);assert_eq!(p.sample,confirmed);assert_eq!(p.pos,20.);
    assert_eq!(p.state.lock().unwrap()["position_known"],false);
    p.event("onStateChange",&json!({"state":2,"currentTime":23.}));
    assert!(p.speed_projection_invalid);assert_eq!(p.sample,confirmed);
    p.event("nowPlaying",&json!({"videoId":"abcdefghijk","state":2,"currentTime":23.,"duration":60}));
    assert!(!p.speed_projection_invalid&&p.speed_anchor.is_none());assert_eq!(p.pos,23.);
}
#[test]
fn rate_pending_navigation_disables_position_before_tick(){
    let mut p=autoplay_fixture();p.pos=10.;let t=Instant::now()-Duration::from_secs(1);p.sample=t;
    {let state=p.state.clone();let mut s=state.lock().unwrap();s["position_known"]=json!(true);s["speed"]=json!(1.);
     p.observe_speed(&mut s,&json!(2.),t+Duration::from_millis(500));assert!(p.speed_anchor.is_some());}
    p.event("playlistModified",&json!({"videoId":"01234567890"}));
    assert!(p.speed_projection_invalid&&p.speed_anchor.is_none());
    assert_eq!(p.state.lock().unwrap()["position_known"],false);
    assert_eq!(p.sample,t);assert_eq!(p.pos,10.);
    p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":-1.,"duration":60}));
    assert!(p.speed_projection_invalid);assert_eq!(p.state.lock().unwrap()["position_known"],false);
    assert_eq!(p.sample,t);
    p.event("nowPlaying",&json!({"videoId":"01234567890","state":1,"currentTime":3.,"duration":60}));
    assert!(!p.speed_projection_invalid&&p.speed_anchor.is_none());
    assert_eq!(p.state.lock().unwrap()["position_known"],true);assert_eq!(p.pos,3.);
    // Reconnect heartbeat cannot resurrect an invalid projection.
    {let state=p.state.clone();let mut s=state.lock().unwrap();p.observe_speed(&mut s,&json!(1.),Instant::now());assert!(p.speed_anchor.is_some());}
    p.disconnect("network_error");assert_eq!(p.state.lock().unwrap()["position_known"],false);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    assert!(p.speed_projection_invalid);assert_eq!(p.state.lock().unwrap()["position_known"],false);
}
#[test]
fn autoplay_is_independent_of_stale_segment_lookup_and_retry(){
    for (setting,observed,want) in [("1","DISABLED","ENABLED"),("0","ENABLED","DISABLED")] {
        let mut p=autoplay_fixture();
        // Model stale previous-video/previous-policy segments while an
        // actual failed lookup is in backoff. No network is started.
        p.lookup_key="old-video-or-policy".to_owned();
        p.retry=Instant::now()+Duration::from_secs(30);
        p.pos=12.;
        {
            let mut s=p.state.lock().unwrap();
            s["policy_overrides"]["skip_sponsorblock"]=json!("1");
            s["policy_overrides"]["auto_play"]=json!(setting);
            s["autoplay"]=json!(observed);
            s["position_known"]=json!(true);
            s["duration"]=json!(60);
            s["segments"]=json!([{"start":10,"end":30}]);
        }
        assert_eq!(p.tick(),Some(("setAutoplayMode".to_owned(),json!({"autoplayMode":want}))));
        assert_eq!(p.state.lock().unwrap()["segments"],json!([]));
        assert!(p.seek.is_none()&&!p.seek_write_pending()&&p.lookup.is_none());
        let ticket=p.take_autoplay_ticket().unwrap();drop(ticket);
        p.refresh_statistics();
        assert!(p.tick().is_none(),"existing cooldown is unchanged");
    }
    for (mode,count) in [("passive",1),("cooperative",2)] {
        let mut p=autoplay_fixture();
        p.lookup_key.clear();
        {
            let mut s=p.state.lock().unwrap();
            s["policy_overrides"]["controller_mode"]=json!(mode);
            s["controller_count"]=json!(count);
        }
        assert!(p.tick().is_none(),"existing controller guards remain");
    }
}
#[test]
fn autoplay_reserves_before_dispatch_and_terminal_release_is_not_cooldown(){
    let mut p=autoplay_fixture();
    assert_eq!(p.tick(),Some(("setAutoplayMode".to_owned(),json!({"autoplayMode":"ENABLED"}))));
    assert!(p.autoplay_pending());
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],true);
    assert_eq!(p.state.lock().unwrap()["muted"],false);
    let ticket=p.take_autoplay_ticket().unwrap();
    assert!(p.take_autoplay_ticket().is_none());
    // Terminal POST job releases the reservation, not the 60s throttle.
    drop(ticket);p.refresh_statistics();
    assert!(!p.autoplay_pending());
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],false);
    assert!(p.manual_deadline.is_some_and(|t|t>Instant::now()));
    assert!(p.tick().is_none());
}
#[test]
fn autoplay_old_writer_ticket_survives_reset_until_job_drop(){
    let mut p=autoplay_fixture();
    assert_eq!(p.tick().unwrap().0,"setAutoplayMode");
    let (tx,rx)=mpsc::sync_channel(1);
    assert!(tx.try_send(p.take_autoplay_ticket().unwrap()).is_ok());
    let in_flight=rx.recv().ok().unwrap();
    // Session lost: the old writer still owns the exact job. Public
    // disconnected and reset of the throttle must not release admission.
    p.reset();
    assert!(p.autoplay_pending());
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],true);
    assert_eq!(p.state.lock().unwrap()["connection"],"disconnected");
    assert!(!p.handoff_trial_clean());
    drop(in_flight);p.refresh_statistics();
    assert!(!p.autoplay_pending());
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],false);
}
#[test]
fn autoplay_unqueued_and_canceled_queue_reservations_release(){
    let mut p=autoplay_fixture();
    assert_eq!(p.tick().unwrap().0,"setAutoplayMode");
    p.reset(); // never handed off
    assert!(!p.autoplay_pending());
    assert!(p.take_autoplay_ticket().is_none());
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],false);
    let mut p=autoplay_fixture();
    assert_eq!(p.tick().unwrap().0,"setAutoplayMode");
    let (tx,rx)=mpsc::sync_channel(1);
    assert!(tx.try_send(p.take_autoplay_ticket().unwrap()).is_ok());
    p.reset();
    assert!(p.autoplay_pending());
    drop(rx); // canceled writer queue drops the owned Post ticket
    p.refresh_statistics();
    assert!(!p.autoplay_pending());
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],false);
}
#[test]
fn connection_is_strictly_two_state_with_separate_retry_fields() {
    let mut p = auto_mute_player();
    let fields = |p: &Player| {
        let s = p.state.lock().unwrap();
        (s["connection"].clone(), s["connection_reason"].clone(),
         s["retry_count"].clone(), s["retry_in_ms"].clone())
    };
    // Initial/unproven is disconnected, no reason yet.
    assert_eq!(fields(&p), (json!("disconnected"), Value::Null, json!(0), json!(0)));
    // No false positive: roster, malformed and unknown events.
    for (name, payload) in [
        ("loungeStatus", json!({"devices": [{"type": "LOUNGE_SCREEN"}]})),
        ("nowPlaying", json!({})), ("onVolumeChanged", json!({"volume": 101})),
        ("unknownEvent", json!({"state": 1})),
    ] {
        p.event(name, &payload);
        assert_eq!(fields(&p).0, "disconnected", "{name}");
    }
    // Valid idle evidence connects and clears reason/retry.
    p.set_retry(4, 1000, "offline");
    assert_eq!(fields(&p), (json!("disconnected"), json!("offline"), json!(4), json!(1000)));
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(fields(&p), (json!("connected"), Value::Null, json!(0), Value::Null));
    // TV-off style loss flips at once; a new attempt keeps the
    // reason/counter for the UI but is due immediately.
    p.disconnect("offline");
    assert_eq!(fields(&p).0, "disconnected");
    p.set_retry(1, 1000, "offline");
    p.reset();
    assert_eq!(fields(&p), (json!("disconnected"), json!("offline"), json!(1), json!(0)));
    // Reconnect on fresh evidence clears everything again, and
    // Auto Mute still acts on the reconnected TV.
    p.event("onVolumeChanged", &json!({"volume": 24, "muted": false}));
    assert_eq!(fields(&p), (json!("connected"), Value::Null, json!(0), Value::Null));
    p.event("adPlaying", &json!({"adVideoId": "01234567890"}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
}
#[test]
fn receiver_evidence_requires_a_valid_payload_but_allows_idle() {
    let mut p = auto_mute_player();
    p.reset();
    let old = Instant::now() - Duration::from_secs(10);
    p.last = old;
    for (name, payload) in [
        ("nowPlaying", json!({})), ("onStateChange", json!({"state": "junk"})),
        ("onVolumeChanged", json!({"volume": 101})), ("onVolumeChanged", json!({"muted": "x"})),
        ("adPlaying", json!(null)), ("onAdStateChange", json!({})),
        ("loungeStatus", json!({"devices": [{"type": "LOUNGE_SCREEN"}]})),
    ] {
        p.event(name, &payload);
        assert_eq!(p.last, old, "{name}");
        assert!(!p.connected(), "{name}");
        assert!(!p.in_ad(), "{name}");
        let s = p.state.lock().unwrap();
        assert_eq!(s["playback"], -2, "{name}");
        assert_eq!(s["volume"], -1, "{name}");
        assert_eq!(s["ad_active"], false, "{name}");
    }
    // Valid auxiliary metadata applies but cannot refresh liveness.
    p.event("nowPlaying", &json!({"duration": 123, "seekableEndTime": 123}));
    assert_eq!(num(&p.state.lock().unwrap()["duration"]), Some(123.));
    assert_eq!(p.last, old);
    // Idle is connected, not disconnected.
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert!(p.connected());
    assert!(p.last > old);
    p.last = old;
    p.event("adPlaying", &Value::Null);
    assert!(!p.in_ad());
    assert_eq!(p.last, old);
    p.event("onVolumeChanged", &json!({"volume": 0, "muted": false}));
    assert!(p.last > old);
    p.event("onVolumeChanged", &json!({"volume": 101, "muted": true}));
    assert_eq!(p.state.lock().unwrap()["volume"], 0);
    assert_eq!(p.state.lock().unwrap()["muted"], true);
}

#[cfg(test)]
fn set_mode(p: &mut Player, mode: &str) {
    let mut s = p.state.lock().unwrap();
    s["policy_overrides"]["auto_mute_mode"] = json!(mode);
    s["policy_overrides"]["mute_ads"] = json!(if mode == "normal" { "1" } else { "0" });
}
#[cfg(test)]
fn aggressive_tv() -> Player {
    let mut p = auto_mute_player();
    set_mode(&mut p, "aggressive");
    p.event("loungeStatus", &json!({"devices": [{"type": "LOUNGE_SCREEN"}, {"type": "REMOTE_CONTROL", "name": "us"}]}));
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    p
}
#[test]
fn auto_mute_mode_legacy_compat() {
    assert_eq!(auto_mute_mode(&json!({"mute_ads": "1"})), "normal");
    assert_eq!(auto_mute_mode(&json!({"mute_ads": "0"})), "off");
    assert_eq!(auto_mute_mode(&json!({"mute_ads": "1", "auto_mute_mode": "aggressive"})), "aggressive");
    assert_eq!(auto_mute_mode(&json!({"mute_ads": "0", "auto_mute_mode": "normal"})), "normal");
    assert_eq!(auto_mute_mode(&json!({})), "off");
    assert_eq!(auto_mute_mode(&json!({"auto_mute_mode": "junk", "mute_ads": "1"})), "normal");
}
#[test]
fn aggressive_mutes_idle_and_restores_only_on_main_playing() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1, json!({"volume": 42, "muted": true}));
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    assert!(p.owned);
    // Paused main content does not restore in aggressive mode.
    p.event("nowPlaying", &json!({"state": 2, "videoId": "abcdefghijk", "currentTime": 5}));
    assert!(p.tick().is_none());
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 6}));
    assert_eq!(p.tick().unwrap().1, json!({"volume": 42, "muted": false}));
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    assert!(!p.owned);
}
#[test]
fn batch_settings_block_during_pending_and_owned_starting_mute() {
    let mut p = aggressive_tv();
    assert_eq!(p.state.lock().unwrap()[settings::AUDIO_BUSY_KEY],json!(false));
    let path = std::env::temp_dir().join(format!("sbtv-batch-audio-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let base = resolve_policy(&json!({}), &json!({}), &json!({})).unwrap();
    let aggressive = resolve_policy(&json!({"auto_mute_mode":"aggressive"}), &json!({}), &json!({})).unwrap();
    let mutate = |s: &mut Value, action: &str, name: Option<&str>| {
        let mut request = json!({"id":"tv","revision":settings::revision_token(s,"epoch"),"action":action});
        if let Some(n) = name {request["name"] = json!(n);}
        settings::mutate(s,&path,"epoch",request.as_object().unwrap())
    };
    {
        let mut s = p.state.lock().unwrap();
        s["_settings_baseline"] = base;
        s["policy_overrides"] = aggressive;
        assert_eq!(mutate(&mut s,"profile.save",Some("Evening")),Ok(true));
    }
    let bytes = std::fs::read(&path).unwrap();
    let assert_busy = |p:&Player| {
        let mut s = p.state.lock().unwrap();
        let before = s.clone();
        for (action,name) in [("profile.apply",Some("Evening")),("reset",None),("undo",None)] {
            assert_eq!(mutate(&mut s,action,name),Err(settings::Error::Busy));
            assert_eq!(*s,before);
            assert_eq!(std::fs::read(&path).unwrap(),bytes);
        }
        let mut public = s.clone();
        settings::sanitize_legacy(&mut public);
        assert!(public.get(settings::AUDIO_BUSY_KEY).is_none());
    };
    p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":true}));
    {let s=p.state.lock().unwrap(); assert_eq!(s["muted"],false);assert_eq!(s["mute_known"],true);assert_ne!(s["ad_active"],true);}
    assert!(p.owned && p.mute_sent.is_some());
    assert_busy(&p); // before any receiver ACK: old public guard admits
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_busy(&p);
    p.reset(); // existing 120s owned recovery survives public state reset
    assert_busy(&p);
    p.event("loungeStatus",&json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL"}]}));
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":6}));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
    assert_busy(&p);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    assert!(!p.owned);
    {
        let mut s=p.state.lock().unwrap();
        assert_eq!(s[settings::AUDIO_BUSY_KEY],json!(false));
        assert_eq!(mutate(&mut s,"reset",None),Ok(true));
        assert_eq!(mutate(&mut s,"profile.apply",Some("Evening")),Ok(true));
        assert_eq!(mutate(&mut s,"undo",None),Ok(true));
    }
    let _=std::fs::remove_file(path);
}
#[test]
fn early_audio_restore_is_opt_in_and_requires_complete_buffering_evidence() {
    for enabled in [false, true] {
        let mut p = aggressive_tv();
        if enabled { p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"] = json!("1"); }
        p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
        p.event("nowPlaying", &json!({"state": 3, "videoId": "abcdefghijk"}));
        assert!(p.tick().is_none());
        p.event("nowPlaying", &json!({"state": 3, "videoId": "abcdefghijk", "currentTime": 0, "duration": 120}));
        if enabled {
            assert_eq!(p.tick().unwrap().1["muted"], false);
            p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
            assert!(p.tick().is_none(), "no remute on same buffering proof");
        } else {
            assert!(p.tick().is_none());
        }
    }
}

#[test]
fn normal_early_audio_restore_only_restores_owned_ad_mute_after_end() {
    for enabled in [false, true] {
        let mut p = aggressive_tv();
        set_mode(&mut p, "normal");
        if enabled { p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"] = json!("1"); }
        p.event("nowPlaying", &json!({"state": 3, "videoId": "abcdefghijk", "currentTime": 0, "duration": 120}));
        assert!(p.tick().is_none(), "Normal never acquires startup mute");
        p.event("adPlaying", &json!({"adState":1,"adVideoId":"12345678901","isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().1["muted"], true);
        p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
        p.event("onAdStateChange", &json!({"adState":0}));
        p.event("nowPlaying", &json!({"state":3,"videoId":"abcdefghijk","currentTime":0,"duration":120}));
        if enabled {
            assert_eq!(p.tick().unwrap().1["muted"], false);
        } else {
            assert!(p.tick().is_none(), "Normal default waits for legacy content evidence");
        }
    }
}

#[cfg(test)]
fn early_content_fixture(hint:Option<&str>,stopped:bool)->Player{
    let mut p=aggressive_tv();set_mode(&mut p,"normal");
    p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"]=json!("1");
    p.event("adPlaying",&json!({"adState":1,"adVideoId":"12345678901","isSkipEnabled":false,
        "contentVideoId":if stopped{None}else{hint}}));
    assert_eq!(p.tick().unwrap().1["muted"],true);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    if stopped{p.event("adPlaying",&json!({"adState":0,"adVideoId":"12345678901","contentVideoId":hint}));}
    p.event("onAdStateChange",&json!({"adState":0}));
    p
}
#[cfg(test)]
fn early_content_start(p:&mut Player,id:&str,marked:bool){
    let mut frame=json!({"state":3,"videoId":id,"currentTime":0,"duration":120});
    if marked{frame["adState"]=json!(0);frame["adCurrentTime"]=json!(12);frame["adVideoId"]=json!("12345678901");frame["adId"]=json!("old-ad");}
    p.event("nowPlaying",&frame);
}
#[test]
fn early_content_direct_identity_and_legacy_fallback_are_conditional(){
    // Positive coherent hint or a stopped hint on an already positively
    // identified ad, followed by independently accepted explicit end.
    for stopped in [false,true]{
        let mut p=early_content_fixture(Some("abcdefghijk"),stopped);
        assert!(p.early_identity.is_some());
        early_content_start(&mut p,"abcdefghijk",true);
        assert!(p.early_at.is_some());
        assert_eq!(p.tick().unwrap().1["muted"],false);
    }
    // Absent and mismatching hints run exactly the old marker guard.
    for expected in [None,Some("ABCDEFGHIJK")]{
        for marked in [false,true]{
            let mut p=early_content_fixture(expected,false);
            early_content_start(&mut p,"abcdefghijk",marked);
            assert_eq!(p.early_at.is_some(),!marked);
            if marked{assert!(p.tick().is_none());}
            else{assert_eq!(p.tick().unwrap().1["muted"],false);}
        }
    }
}
#[test]
fn early_content_hint_does_not_authorize_active_or_orphan_ad_or_manual_mute(){
    let mut p=aggressive_tv();set_mode(&mut p,"normal");
    p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"]=json!("1");
    // Stopped-only orphan may carry metadata but not early identity.
    p.event("adPlaying",&json!({"adState":0,"adVideoId":"12345678901","contentVideoId":"abcdefghijk"}));
    p.event("onAdStateChange",&json!({"adState":0}));
    assert!(p.early_identity.is_none());early_content_start(&mut p,"abcdefghijk",true);assert!(p.early_at.is_none());
    let mut p=early_content_fixture(Some("abcdefghijk"),false);
    // Positive ad marker cannot be overridden, even after a prior end.
    p.event("nowPlaying",&json!({"state":3,"videoId":"abcdefghijk","currentTime":0,"duration":120,"adState":1}));
    assert!(p.early_at.is_none());assert!(p.tick().is_none());
    let mut p=early_content_fixture(Some("abcdefghijk"),false);
    p.owned=false; // pre-muted/manual mute remains outside Core ownership
    early_content_start(&mut p,"abcdefghijk",true);
    assert!(p.early_at.is_some());assert!(p.tick().is_none());
}
#[test]
fn early_content_new_shortcut_requires_exact_explicit_end_not_legacy_cast(){
    for (name,end) in [
        ("onAdStateChange",json!({"adState":0.5,"adId":"12345678901"})),
        ("onAdStateChange",json!({"adState":0,"state":1084})),
        ("onAdStateChange",json!({"state":1082,"adState":"invalid"})),
        ("nowPlaying",json!({"state":1082.5,"videoId":"abcdefghijk"})),
        ("nowPlaying",json!({"state":1082,"adState":1})),
        ("unknownEvent",json!({"state":1082})),
    ]{
        let mut p=aggressive_tv();set_mode(&mut p,"normal");
        p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"]=json!("1");
        p.event("adPlaying",&json!({"adState":1,"adVideoId":"12345678901","contentVideoId":"abcdefghijk"}));
        assert!(p.ad.as_ref().unwrap().early_hint_at.is_some());
        p.event(name,&end);
        // These inputs are accepted by the legacy parser/casts. Preserve
        // its end behavior but never import a malformed end's hint.
        assert!(p.ad.is_none());assert!(p.early_identity.is_none());
        early_content_start(&mut p,"abcdefghijk",true);assert!(p.early_at.is_none());
        early_content_start(&mut p,"abcdefghijk",false);assert!(p.early_at.is_some());
    }
    let mut p=aggressive_tv();set_mode(&mut p,"normal");
    p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"]=json!("1");
    p.event("adPlaying",&json!({"adState":1,"adVideoId":"12345678901"}));
    p.event("adPlaying",&json!({"adState":0,"state":1084,"adVideoId":"12345678901","contentVideoId":"abcdefghijk"}));
    assert!(p.ad.as_ref().unwrap().early_hint_at.is_none());
    p.event("onAdStateChange",&json!({"adState":0}));
    assert!(p.early_identity.is_none());early_content_start(&mut p,"abcdefghijk",true);assert!(p.early_at.is_none());
}
#[test]
fn early_content_hint_expires_and_clears_on_new_epoch_navigation_and_session(){
    for how in 0..4{
        let mut p=early_content_fixture(Some("abcdefghijk"),false);
        match how{
            0=>{p.early_identity.as_mut().unwrap().1=Instant::now()-Duration::from_secs(1);},
            1=>{p.event("playlistModified",&json!({"videoId":"ABCDEFGHIJK"}));},
            2=>{p.event("adPlaying",&json!({"adState":1,"adVideoId":"22222222222"}));p.event("onAdStateChange",&json!({"adState":0}));},
            _=>{p.disconnect("network_error");p.reset();}
        }
        early_content_start(&mut p,"abcdefghijk",true);assert!(p.early_identity.is_none());assert!(p.early_at.is_none());
    }
    let mut p=early_content_fixture(Some("abcdefghijk"),false);
    p.state.lock().unwrap()["command_pending"]=json!(true);
    early_content_start(&mut p,"abcdefghijk",true);assert!(p.early_at.is_none());assert!(p.tick().is_none());
    let mut p=early_content_fixture(Some("abcdefghijk"),false);
    p.retired_playback_nonces.push_back("CPNfixture_A0001".into());
    p.event("nowPlaying",&json!({"state":3,"videoId":"abcdefghijk","currentTime":0,"duration":120,
        "adState":0,"adId":"old-ad","cpn":"CPNfixture_A0001"}));
    assert!(p.early_at.is_none());assert!(p.tick().is_none());
}
#[test]
fn early_audio_restore_never_overrides_observed_ad_or_incomplete_proof() {
    let mut p = aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"] = json!("1");
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    p.event("nowPlaying", &json!({"state": 3, "videoId": "abcdefghijk", "currentTime": 0, "duration": 120, "adState": 1}));
    assert!(p.tick().is_none());
    p.event("adPlaying", &json!({"adState": 1,"adVideoId":"abcdefghijk","isSkipEnabled":false}));
    p.event("nowPlaying", &json!({"state": 3, "videoId": "12345678901", "currentTime": 0, "duration": 120}));
    assert!(p.in_ad());
    assert!(p.tick().is_none());
}

#[test]
fn aggressive_never_acquires_premuted_or_shared_or_stale() {
    // Pre-muted TV is never acquired.
    let mut p = aggressive_tv();
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert!(p.tick().is_none());
    assert!(!p.owned);
    // Two controllers: aggressive stands down even in standard mode.
    let mut p = aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["controller_mode"] = json!("standard");
    p.event("loungeStatus", &json!({"devices": [{"type": "LOUNGE_SCREEN"}, {"type": "REMOTE_CONTROL"}, {"type": "REMOTE_CONTROL"}]}));
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert!(p.tick().is_none());
    // Stale audio sample: re-probe instead of acting.
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    p.volume_at = Some(Instant::now() - Duration::from_secs(10));
    assert!(p.awaiting_volume());
    assert!(p.tick().is_none());
    // Unknown playback (-2) is not non-main evidence.
    let mut p = aggressive_tv();
    assert!(p.tick().is_none());
}
#[test]
fn aggressive_manual_unmute_suppresses_until_main() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    // User unmutes: do not fight them while still idle.
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    assert!(!p.owned);
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert!(p.tick().is_none());
    // Main playing transition ends suppression; next idle mutes.
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 1}));
    assert!(p.tick().is_none());
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    p.last_mute_at = None;
    assert_eq!(p.tick().unwrap().1["muted"], true);
}
#[cfg(test)]
fn aggressive_idle_receiver_unmuted() -> Player {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    assert!(!p.owned && p.audio_suppressed);
    assert_eq!(p.idle_unmute_rearm_volume, Some(42));
    p.last_mute_at = None;
    p
}
#[test]
fn aggressive_idle_external_unmute_rearms_for_proven_preroll() {
    let mut p = aggressive_idle_receiver_unmuted();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert!(p.tick().is_none(), "do not fight unmute in the menu");
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    let (cmd, args) = p.tick().expect("new ad must re-arm idle-origin mute");
    assert_eq!(cmd, "setVolume");
    assert_eq!(args, json!({"volume": 42, "muted": true}));
    assert!(!p.audio_suppressed && p.idle_unmute_rearm_volume.is_none());
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"], "confirmed");
}
#[cfg(test)]
fn aggressive_tv_home_navigation(rearm: bool) -> Player {
    let mut p = if rearm { aggressive_idle_receiver_unmuted() } else { aggressive_tv() };
    p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"] = json!("1");
    p.event("nowPlaying", &json!({"state":-1,"videoId":""}));
    // Real TV-origin navigation notifications are not local commands.
    p.event("playlistModified", &json!({"videoId":"abcdefghijk","hasNext":true}));
    assert_eq!(p.pending_video, "abcdefghijk");
    assert!(p.pending.is_none());
    p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
    assert!(p.tick().is_none(), "navigation alone proves neither content nor an ad");
    p
}

#[test]
fn tv_home_unskippable_preroll_mutes_even_with_pending_video() {
    for rearm in [false, true] {
        let mut p = aggressive_tv_home_navigation(rearm);
        // The pre-patch gate blocked both paths (navigation_pending, or
        // suppressed for the prior acknowledged idle mute/rearm path).
        p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false,"adVideoId":"lmnopqrstuv"}));
        let (cmd,args) = p.tick().expect("confirmed preroll must not await the main video");
        assert_eq!(cmd,"setVolume");
        assert_eq!(args,json!({"volume":42,"muted":true}));
        assert_eq!(p.pending_video,"abcdefghijk","retain navigation and media proof gate");
        assert!(!p.audio_suppressed);
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        assert_eq!(p.state.lock().unwrap()["ad_mute_reason"],"confirmed");
        assert!(p.tick().is_none(),"no restore while the preroll is active");
        p.event("onAdStateChange",&json!({"adState":0}));
        assert_eq!(p.pending_video,"abcdefghijk");
        assert!(p.tick().is_none(),"ad end without main proof is not restore permission");
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":1,"duration":20}));
        assert!(p.pending_video.is_empty());
        assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
    }
}

#[test]
fn tv_pending_preroll_does_not_restore_on_stale_previous_video_playing() {
    let mut p = aggressive_tv();
    p.event("nowPlaying",&json!({"state":1,"videoId":"01234567890","currentTime":10,"duration":30}));
    p.event("playlistModified",&json!({"videoId":"abcdefghijk"}));
    assert_eq!(p.pending_video,"abcdefghijk");
    p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    p.event("adPlaying",&json!({"adState":1,"adVideoId":"lmnopqrstuv","isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("onAdStateChange",&json!({"adState":0}));
    // Delayed Playing for the previous ID is real receiver playback
    // evidence, but does not acknowledge the currently pending target.
    p.event("nowPlaying",&json!({"state":1,"videoId":"01234567890","currentTime":11,"duration":30}));
    assert_eq!(p.pending_video,"abcdefghijk");
    assert!(p.tick().is_none(),"previous video cannot restore pending target's mute");
    assert!(p.owned && p.preroll_owned);
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":1,"duration":20}));
    assert!(p.pending_video.is_empty());
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    assert!(!p.owned && !p.preroll_owned);
}

#[test]
fn tv_pending_preroll_verified_navigation_abort_restores_old_main() {
    let mut p=aggressive_tv();
    p.event("nowPlaying",&json!({"state":1,"videoId":"01234567890","currentTime":10,"duration":30}));
    p.event("playlistModified",&json!({"videoId":"abcdefghijk"}));
    p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().1["muted"],true);
    assert!(p.preroll_owned);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("onAdStateChange",&json!({"adState":0}));
    p.event("nowPlaying",&json!({"state":1,"videoId":"01234567890","currentTime":11,"duration":30}));
    assert!(p.tick().is_none());
    // Explicit playlist refresh to the already confirmed old video is
    // the existing navigation-cancellation path, not a stale main frame.
    p.event("playlistModified",&json!({"videoId":"01234567890"}));
    assert!(p.pending_video.is_empty());
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
}

#[test]
fn tv_pending_navigation_does_not_change_legacy_owned_mute_restore() {
    let mut p=aggressive_tv();
    p.event("nowPlaying",&json!({"state":1,"videoId":"01234567890","currentTime":10,"duration":30}));
    p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().1["muted"],true);
    assert!(!p.preroll_owned);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("playlistModified",&json!({"videoId":"abcdefghijk"}));
    p.event("onAdStateChange",&json!({"adState":0}));
    p.event("nowPlaying",&json!({"state":1,"videoId":"01234567890","currentTime":11,"duration":30}));
    assert_eq!(p.pending_video,"abcdefghijk");
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
}

#[test]
fn tv_pending_preroll_revokes_only_positive_proof_on_contradictory_ad_state() {
    for (event,payload) in [
        ("adPlaying",json!({"adState":0,"state":1081})),
        ("adPlaying",json!({"adState":"unknown","state":1081})),
        ("adPlaying",json!({"state":2})),
        ("adPlaying",json!({"adState":1,"state":1083})),
        ("onAdStateChange",json!({"adState":1083})),
        ("onAdStateChange",json!({"adState":1084})),
        ("onAdStateChange",json!({"state":1085})),
    ] {
        let mut p=aggressive_tv_home_navigation(false);
        p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
        assert!(p.ad.as_ref().unwrap().positive_ad_at.is_some());
        p.event(event,&payload);
        assert!(p.ad.as_ref().unwrap().positive_ad_at.is_none());
        // No speculative reclassification or skip-confirmation of unknown
        // provider states. Only the additional MUTE gate is revoked.
        assert!(p.in_ad());
        assert!(p.tick().is_none());
        assert!(!p.owned);
        assert_eq!(p.pending_video,"abcdefghijk");
        p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":true}));
    }
}

#[test]
fn tv_home_preroll_exception_keeps_existing_safety_guards() {
    for guard in ["unproven","stale_ad","stale_volume","multiple_controllers",
        "missing_roster","unknown_volume","local_navigation","passive","snoozed","manual","changed_volume","pre_muted"] {
        let mut p = aggressive_tv_home_navigation(guard=="changed_volume" || guard=="manual");
        if guard=="unproven" {
            // Valid auxiliary ad metadata is not positive ad-state evidence.
            p.event("adPlaying",&json!({"adId":"opaque-ad"}));
        } else {
            p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
        }
        match guard {
            "stale_ad" => p.ad.as_mut().unwrap().positive_ad_at=Some(Instant::now()-Duration::from_secs(16)),
            "stale_volume" => p.volume_at=Some(Instant::now()-Duration::from_secs(6)),
            "multiple_controllers" => p.event("loungeStatus",&json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL"},{"type":"REMOTE_CONTROL"}]})),
            "missing_roster" => p.roster_seen=false,
            "unknown_volume" => p.state.lock().unwrap()["mute_known"]=json!(false),
            "local_navigation" => {
                let mut s=p.state.lock().unwrap();
                s["command_pending"]=json!(true);
                s["command_action"]=json!("next");
            },
            "passive" => p.state.lock().unwrap()["policy_overrides"]["controller_mode"]=json!("passive"),
            "snoozed" => {crate::snooze::set(&mut p.state.lock().unwrap(),"15m").unwrap();},
            "manual" => {
                p.state.lock().unwrap()["command_pending"]=json!(true);
                assert!(p.manual(json!({"action":"mute","value":0})).is_some());
            },
            "changed_volume" => p.event("onVolumeChanged",&json!({"volume":30,"muted":false})),
            "pre_muted" => p.event("onVolumeChanged",&json!({"volume":42,"muted":true})),
            _ => {}
        }
        assert!(p.tick().is_none(),"{guard} must not dispatch a new mute");
        assert!(!p.owned,"{guard} must not acquire audio ownership");
        assert_eq!(p.pending_video,"abcdefghijk");
    }
}

#[test]
fn aggressive_idle_rearm_waits_for_fresh_audio_evidence() {
    let mut p = aggressive_idle_receiver_unmuted();
    p.volume_at = Some(Instant::now() - Duration::from_secs(6));
    p.event("adPlaying", &json!({"adState":1,"isSkipEnabled":false}));
    assert!(p.tick().is_none(), "stale volume cannot re-arm");
    assert!(p.audio_suppressed && p.idle_unmute_rearm_volume.is_some());
    p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
}
#[test]
fn aggressive_idle_rearm_does_not_override_volume_or_shared_control() {
    let mut p = aggressive_idle_receiver_unmuted();
    p.event("onVolumeChanged", &json!({"volume": 30, "muted": false}));
    assert!(p.idle_unmute_rearm_volume.is_none());
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    assert!(p.tick().is_none());
    assert!(p.audio_suppressed);
    let mut p = aggressive_idle_receiver_unmuted();
    p.event("loungeStatus", &json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL"},{"type":"REMOTE_CONTROL"}]}));
    assert!(p.idle_unmute_rearm_volume.is_none());
    p.event("loungeStatus", &json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL"}]}));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    assert!(p.tick().is_none());
}
#[test]
fn aggressive_idle_rearm_respects_explicit_manual_control() {
    let mut p = aggressive_idle_receiver_unmuted();
    p.state.lock().unwrap()["command_pending"] = json!(true);
    assert!(p.manual(json!({"action":"mute","value":0})).is_some());
    assert!(p.audio_suppressed && p.idle_unmute_rearm_volume.is_none());
}
#[test]
fn aggressive_unmute_during_ad_remains_suppressed() {
    let mut p = aggressive_tv();
    p.event("adPlaying", &json!({"adState":1,"adVideoId":"abcdefghijk","isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
    assert!(p.audio_suppressed && p.idle_unmute_rearm_volume.is_none());
    p.last_mute_at = None;
    p.event("adPlaying", &json!({"adState":1,"adVideoId":"lmnopqrstuv","isSkipEnabled":false}));
    assert!(p.tick().is_none(), "do not override an unmute during the ad pod");
}
#[test]
fn aggressive_idle_partial_unmute_is_not_rearmed() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state":-1,"videoId":""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged", &json!({"muted":false}));
    assert!(p.audio_suppressed && p.idle_unmute_rearm_volume.is_none());
    p.last_mute_at = None;
    p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
    p.event("adPlaying", &json!({"adState":1,"isSkipEnabled":false}));
    assert!(p.tick().is_none());
}
#[test]
fn aggressive_volume_change_relinquishes_ownership() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    assert!(p.owned);
    // External volume change while we own the mute.
    p.event("onVolumeChanged", &json!({"volume": 30, "muted": true}));
    assert!(!p.owned);
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 1}));
    assert!(p.tick().is_none(), "must not restore over external change");
}
#[test]
fn off_never_mutes_and_hands_owned_audio_back() {
    let mut p = auto_mute_player();
    set_mode(&mut p, "off");
    p.event("onVolumeChanged", &json!({"volume": 23, "muted": false}));
    p.event("adPlaying", &json!({"adVideoId": "01234567890", "isSkipEnabled": false}));
    assert!(p.tick().is_none());
    // Switching aggressive -> off restores our owned mute at idle.
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    set_mode(&mut p, "off");
    assert_eq!(p.tick().unwrap().1["muted"], false);
}
#[test]
fn normal_does_not_mute_idle() {
    let mut p = auto_mute_player(); // legacy mute_ads=1 => normal
    p.event("loungeStatus", &json!({"devices": [{"type": "LOUNGE_SCREEN"}, {"type": "REMOTE_CONTROL"}]}));
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert!(p.tick().is_none());
    p.event("nowPlaying", &json!({"state": 2, "videoId": "abcdefghijk", "currentTime": 3}));
    assert!(p.tick().is_none());
}
#[test]
fn multi_tv_auto_mute_is_independent() {
    let mut a = aggressive_tv();
    let mut b = aggressive_tv();
    a.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    b.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 9}));
    assert_eq!(a.tick().unwrap().1["muted"], true);
    assert!(b.tick().is_none());
    a.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    // B's manual unmute suppression must not leak into A.
    b.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    assert!(a.owned);
    a.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 2}));
    assert_eq!(a.tick().unwrap().1["muted"], false);
    assert!(b.tick().is_none());
}

// --- Audio restore regression matrix (candidate) ---
#[cfg(test)]
fn owned_ad_muted() -> Player {
    let mut p = auto_mute_player(); // normal mode
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": false}));
    p.event("adPlaying", &json!({"adVideoId": "01234567890", "isSkipEnabled": false}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    p
}
#[cfg(test)]
fn restore_dispatched() -> Player {
    let mut p = owned_ad_muted();
    p.event("onAdStateChange", &json!({"adState": 0}));
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 3}));
    assert_eq!(p.tick().unwrap().1, json!({"volume": 40, "muted": false}));
    p
}
#[cfg(test)]
fn backdate_restore(p: &mut Player, ms: u64) {
    if let Some(r) = &mut p.restore {
        r.last_sent = Some(Instant::now() - Duration::from_millis(ms));
    }
}
#[test]
fn restore_waits_for_main_evidence_not_buffering_or_timeout() {
    for end in [0, 1082] {
        // Natural end and skip end both restore, only on main evidence.
        let mut p = owned_ad_muted();
        p.event("onAdStateChange", &json!({"adState": end}));
        p.event("nowPlaying", &json!({"state": 3, "videoId": "abcdefghijk"}));
        assert!(p.tick().is_none(), "buffering must not restore");
        assert!(p.audio_urgent(), "owned mute awaiting main is urgent");
        p.event("nowPlaying", &json!({"state": 2, "videoId": "abcdefghijk", "currentTime": 3}));
        assert_eq!(p.tick().unwrap().1["muted"], false, "normal paused restore");
        p.event("onVolumeChanged", &json!({"volume": 40, "muted": false}));
        assert!(!p.owned);
    }
}
#[test]
fn restore_retry_needs_fresh_volume_and_is_bounded() {
    let mut p = restore_dispatched();
    // Duplicate main/volume events do not duplicate the dispatch.
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 4}));
    assert!(p.tick().is_none());
    for attempt in 2..=RESTORE_MAX_ATTEMPTS {
        backdate_restore(&mut p, 3000);
        // Lost ack + no fresh sample: probe, never blind resend.
        assert!(p.awaiting_volume());
        assert!(p.tick().is_none(), "attempt {attempt} needs fresh volume");
        p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
        assert_eq!(p.tick().unwrap().1["muted"], false, "attempt {attempt}");
    }
    // Budget spent + fresh muted sample: uncertainty, stop sending,
    // keep ownership; a later main transition re-arms.
    backdate_restore(&mut p, 3000);
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    assert!(p.tick().is_none());
    assert!(p.owned && p.restore.is_none());
    p.event("nowPlaying", &json!({"state": 2, "videoId": "abcdefghijk", "currentTime": 9}));
    assert!(p.tick().is_none());
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 10}));
    assert_eq!(p.tick().unwrap().1["muted"], false);
}
#[test]
fn restore_retry_ignores_partial_volume_events() {
    let mut p = restore_dispatched();
    backdate_restore(&mut p, 3000);
    // Neither half of an audio sample is fresh restore evidence:
    // volume-only must not open the retry gate, and muted-only must
    // not let a retry reuse the stale stored volume.
    p.event("onVolumeChanged", &json!({"volume": 40}));
    assert!(p.owned && p.restore.is_some(), "same volume is not intervention");
    assert!(p.awaiting_volume());
    assert!(p.tick().is_none(), "volume-only event must not retry restore");
    p.event("onVolumeChanged", &json!({"muted": true}));
    assert!(p.awaiting_volume(), "muted-only event still needs getVolume");
    assert!(p.tick().is_none(), "muted-only event must not retry restore");
    p.event("onVolumeChanged", &json!({"volume": 101, "muted": true}));
    assert!(p.awaiting_volume(), "invalid volume is not a complete sample");
    assert!(p.tick().is_none(), "invalid volume must not retry restore");
    // The next complete sample reveals manual intervention during
    // the pending window: cancel ownership instead of unmuting.
    p.event("onVolumeChanged", &json!({"volume": 25, "muted": true}));
    assert!(!p.owned);
    assert!(p.tick().is_none());
    // A muted-only unmute ack is still an ack: it closes ownership
    // even though it does not advance the fresh-sample sequence.
    let mut p = restore_dispatched();
    p.event("onVolumeChanged", &json!({"muted": false}));
    assert!(!p.owned && p.restore.is_none());
}
#[test]
fn volume_only_manual_change_cancels_restore_immediately() {
    // A changed volume is manual intervention even without a muted
    // field; do not wait for a later complete sample.
    let mut p = restore_dispatched();
    p.event("onVolumeChanged", &json!({"volume": 25}));
    assert!(!p.owned && p.restore.is_none() && p.audio_suppressed);
    assert!(p.tick().is_none(), "manual volume must not be unmuted over");
    // Same rule for sample-exact Aggressive ownership before restore.
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    assert!(p.owned);
    p.event("onVolumeChanged", &json!({"volume": 30}));
    assert!(!p.owned && p.audio_suppressed);
}
#[test]
fn restore_cancelled_by_user_volume_passive_and_stale_evidence() {
    // User volume change during the pending window.
    let mut p = restore_dispatched();
    p.event("onVolumeChanged", &json!({"volume": 25, "muted": true}));
    assert!(!p.owned);
    assert!(p.tick().is_none());
    // Passive cancels and suppresses until the next main transition.
    let mut p = restore_dispatched();
    p.state.lock().unwrap()["policy_overrides"]["controller_mode"] = json!("passive");
    assert!(p.tick().is_none());
    assert!(p.restore.is_none() && p.owned);
    p.state.lock().unwrap()["policy_overrides"]["controller_mode"] = json!("cooperative");
    assert!(p.tick().is_none(), "suppressed while same main continues");
    p.event("nowPlaying", &json!({"state": 2, "videoId": "abcdefghijk", "currentTime": 5}));
    assert!(p.tick().is_none());
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 6}));
    assert_eq!(p.tick().unwrap().1["muted"], false);
    // Stale content evidence: timeout alone never retries.
    let mut p = restore_dispatched();
    p.content_at = Some(Instant::now() - Duration::from_secs(20));
    backdate_restore(&mut p, 10000);
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    assert!(p.tick().is_none());
    assert!(p.restore.is_none() && p.owned);
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    assert_eq!(p.tick().unwrap().1["muted"], false);
}
#[test]
fn back_to_back_ad_re_mutes_after_delayed_unmute_ack() {
    let mut p = restore_dispatched();
    // New ad before the unmute ack: pending restore cancelled.
    p.event("adPlaying", &json!({"adVideoId": "11234567890", "isSkipEnabled": false}));
    assert!(p.restore.is_none());
    assert!(p.tick().is_none(), "still muted, nothing to send");
    // Delayed ack of our unmute lands inside the new ad.
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": false}));
    assert!(p.owned, "our ack is not manual intervention");
    p.last_mute_at = Some(Instant::now() - Duration::from_secs(1));
    assert_eq!(p.tick().unwrap().1["muted"], true, "re-mute new ad");
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    p.event("onAdStateChange", &json!({"adState": 0}));
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 3}));
    assert_eq!(p.tick().unwrap().1["muted"], false);
    // Reordered stale muted sample after a completed restore: the TV
    // is treated as pre-muted, never force-unmuted.
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": false}));
    assert!(!p.owned);
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    assert!(p.tick().is_none());
}
#[test]
fn aggressive_restore_needs_sole_controller_and_main_playing() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    p.event("nowPlaying", &json!({"state": 3, "videoId": "abcdefghijk"}));
    assert!(p.tick().is_none(), "buffering does not restore aggressive");
    // A second controller appearing blocks restore (shared control).
    p.event("loungeStatus", &json!({"devices": [{"type": "LOUNGE_SCREEN"}, {"type": "REMOTE_CONTROL"}, {"type": "REMOTE_CONTROL"}]}));
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 2}));
    assert!(p.tick().is_none());
    p.event("loungeStatus", &json!({"devices": [{"type": "LOUNGE_SCREEN"}, {"type": "REMOTE_CONTROL"}]}));
    assert_eq!(p.tick().unwrap().1["muted"], false);
}
#[test]
fn aggressive_reconnect_partial_mute_report_does_not_lose_owned_audio() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": -1, "videoId": ""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    p.reset();
    p.event("onVolumeChanged", &json!({"muted": true}));
    assert!(p.owned, "unknown volume after reconnect is not a changed volume");
    p.event("onVolumeChanged", &json!({"volume": 101, "muted": true}));
    assert!(p.owned, "invalid volume also cannot revoke ownership");
    p.event("loungeStatus", &json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL"}]}));
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":3}));
    p.event("onVolumeChanged", &json!({"volume":42}));
    assert!(p.awaiting_volume() && p.owned);
    assert!(p.tick().is_none(), "two partial samples cannot authorize unmute");
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    assert_eq!(p.tick().unwrap().1, json!({"volume":42,"muted":false}));
    p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
    assert!(!p.owned && p.restore.is_none());
    assert!(p.tick().is_none());
}
#[test]
fn reconnect_real_volume_change_still_relinquishes_aggressive_ownership() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state":-1,"videoId":""}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    p.reset();
    p.event("onVolumeChanged", &json!({"muted":true}));
    assert!(p.owned);
    p.event("onVolumeChanged", &json!({"volume":30,"muted":true}));
    assert!(!p.owned && p.audio_suppressed);
    p.event("loungeStatus", &json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL"}]}));
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":1}));
    assert!(p.tick().is_none(), "do not unmute after a real external volume change");
}
#[test]
fn normal_reconnect_requires_a_complete_audio_sample() {
    let mut p = owned_ad_muted();
    p.reset();
    p.event("onVolumeChanged", &json!({"muted":true}));
    p.event("onVolumeChanged", &json!({"volume":40}));
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":1}));
    assert!(p.owned && p.awaiting_volume());
    assert!(p.tick().is_none());
    p.event("onVolumeChanged", &json!({"volume":40,"muted":true}));
    assert_eq!(p.tick().unwrap().1, json!({"volume":40,"muted":false}));
}
#[test]
fn pre_muted_restart_and_new_receiver_never_restore() {
    // Normal mode, TV already muted before the ad.
    let mut p = auto_mute_player();
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    p.event("adPlaying", &json!({"adVideoId": "01234567890", "isSkipEnabled": false}));
    assert!(p.tick().is_none());
    p.event("onAdStateChange", &json!({"adState": 0}));
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 1}));
    assert!(p.tick().is_none() && !p.owned);
    // Restart / new receiver: a fresh Player owns nothing.
    let mut p = auto_mute_player();
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": true}));
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 1}));
    assert!(p.tick().is_none() && !p.owned);
}
#[test]
fn mode_off_during_pending_restore_hands_back() {
    let mut p = restore_dispatched();
    set_mode(&mut p, "off");
    assert_eq!(p.tick().unwrap().1["muted"], false);
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": false}));
    assert!(!p.owned);
}
#[test]
fn evidence_kinds_are_distinguished() {
    let mut p = auto_mute_player();
    let old = Instant::now() - Duration::from_secs(30);
    p.volume_at = Some(old);
    p.playback_at = Some(old);
    p.content_at = Some(old);
    // Roster, currentTime-only and volume-only frames refresh nothing.
    p.event("loungeStatus", &json!({"devices": [{"type": "LOUNGE_SCREEN"}, {"type": "REMOTE_CONTROL"}]}));
    p.event("nowPlaying", &json!({"currentTime": 12}));
    p.event("onVolumeChanged", &json!({"volume": 40}));
    assert_eq!(p.volume_at, Some(old));
    assert_eq!(p.playback_at, Some(old));
    assert_eq!(p.content_at, Some(old));
    // Complete audio sample and actual state evidence do refresh.
    p.event("onVolumeChanged", &json!({"volume": 40, "muted": false}));
    assert!(p.volume_at.unwrap() > old);
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 12}));
    assert!(p.playback_at.unwrap() > old);
    assert!(p.content_at.unwrap() > old);
    assert!(p.main_at.is_some());
}
#[test]
fn restore_latency_synthetic_percentiles() {
    // Synthetic model only (no TV): dispatch at confirmed-main
    // eligibility (t=0), ack delay uniform 40..640 ms, 5% lost ack
    // recovered by fresh-volume probe + retry at the 550 ms schedule.
    let mut seed = 0x1234_5678u64;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as u32
    };
    let mut samples: Vec<u32> = (0..1000)
        .map(|_| {
            let ack = 40 + next() % 601;
            if next() % 100 < 5 {
                550 + 40 + next() % 601
            } else {
                ack
            }
        })
        .collect();
    samples.sort_unstable();
    let (p50, p95) = (samples[500], samples[950]);
    println!("synthetic restore main->ack ms: n=1000 p50={p50} p95={p95}");
    assert!(p50 < 450 && p95 < 1300, "p50={p50} p95={p95}");
}

#[test]
fn p0_aggressive_cooperative_connected_adplaying_dispatches_one_mute_and_ack() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    p.event("adPlaying", &json!({"adState": "1", "isSkippable": "true", "isSkipEnabled": "false"}));
    let (cmd, args) = p.tick().expect("eligible ad must dispatch mute");
    assert_eq!(cmd, "setVolume");
    assert_eq!(args, json!({"volume": 42, "muted": true}));
    assert!(p.tick().is_none(), "exactly one dispatch before ack/throttle");
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    let s = p.state.lock().unwrap();
    assert_eq!(s["ad_mute_attempts"], 1);
    assert!(s["ad_dispatch_ms"].is_number());
    assert!(s["ad_mute_ms"].is_number());
}
#[test]
fn p0_same_video_playlist_update_does_not_block_aggressive_ad_mute() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    p.event("playlistModified", &json!({"videoId": "abcdefghijk"}));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    assert_eq!(p.tick().expect("same-video playlist must not block").1["muted"], true);
}
#[test]
fn p0_ad_position_updates_do_not_reset_missing_end_main_transition_timer() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    p.event("adPlaying", &json!({"adVideoId": "01234567890", "adCurrentTime": 1, "adDuration": 30, "isSkipEnabled": false}));
    assert_eq!(p.tick().unwrap().1["muted"], true);
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    // Seven seconds after the ad epoch began, position frames are
    // still arriving; a confirmed main Playing frame is ad exit even
    // though the latest position sample is fresh.
    if let Some(a) = &mut p.ad {
        a.epoch_started = Instant::now() - Duration::from_secs(7);
    }
    p.event("adPlaying", &json!({"adVideoId": "01234567890", "adCurrentTime": 7, "adDuration": 30, "isSkipEnabled": false}));
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 31}));
    assert!(!p.in_ad(), "main transition must not wait another 6s");
    assert_eq!(p.tick().expect("restore after missing ad-end").1["muted"], false);
}
#[test]
fn p0_stale_volume_at_ad_start_probes_then_mutes_and_skip_does_not_starve() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    p.volume_at = Some(Instant::now() - Duration::from_secs(6));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": true}));
    assert!(p.awaiting_volume(), "ad start must urgently need fresh volume");
    assert_eq!(p.tick().unwrap().0, "skipAd", "first skip may win immediately");
    // Skip did not end the ad. Fresh volume arrives; mute must be
    // next rather than another skip retry after the skip grace.
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    if let Some(a) = &mut p.ad {
        a.at = Instant::now() - Duration::from_millis(1600);
        a.skip_sent_at = Some(Instant::now() - Duration::from_millis(1600));
    }
    let (cmd, args) = p.tick().expect("delayed skip must not starve mute");
    assert_eq!(cmd, "setVolume");
    assert_eq!(args["muted"], true);
}
#[test]
fn p0_volume_only_event_does_not_refresh_mute_freshness() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    let old = Instant::now() - Duration::from_secs(6);
    p.volume_at = Some(old);
    p.event("onVolumeChanged", &json!({"volume": 42}));
    assert_eq!(p.volume_at, Some(old));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    assert!(p.tick().is_none(), "stale mute state must not dispatch");
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    assert_eq!(p.tick().expect("complete sample unblocks").1["muted"], true);
}

#[test]
fn snooze_blocks_new_ad_actions_but_not_owned_audio_restore(){
    let mut p=aggressive_tv();
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":1}));
    crate::snooze::set(&mut p.state.lock().unwrap(),"15m").unwrap();
    p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":true}));
    assert!(p.tick().is_none());assert!(!p.owned);
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"],"snoozed");
    let mut p=owned_ad_muted();
    crate::snooze::set(&mut p.state.lock().unwrap(),"1h").unwrap();
    p.event("onAdStateChange",&json!({"adState":0}));
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":3}));
    assert_eq!(p.tick().unwrap().1,json!({"volume":40,"muted":false}));
    p.event("onVolumeChanged",&json!({"volume":40,"muted":false}));
    assert!(!p.owned);
    assert!(crate::snooze::status(&p.state.lock().unwrap())["active"]==true);
}
#[test]
fn p0_ad_mute_reason_distinguishes_guard_queue_and_transport() {
    // Pre-muted guard.
    let mut p = aggressive_tv();
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    assert!(p.tick().is_none());
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"], "pre_muted");
    // Stale-volume guard, counted once per reason transition.
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 1}));
    p.volume_at = Some(Instant::now() - Duration::from_secs(6));
    p.event("adPlaying", &json!({"adState": 1, "isSkipEnabled": false}));
    assert!(p.tick().is_none());
    assert!(p.tick().is_none());
    {
        let s = p.state.lock().unwrap();
        assert_eq!(s["ad_mute_reason"], "stale_volume");
        assert_eq!(s["ad_mute_blocked_count"], 1);
        assert!(s["ad_volume_age_ms"].as_u64().unwrap() >= 6000);
    }
    // Transport failure after dispatch is distinct and retryable.
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": false}));
    assert_eq!(p.tick().unwrap().0, "setVolume");
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"], "dispatched");
    p.auto_command_failed("setVolume");
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"], "transport_failed");
    assert_eq!(p.tick().unwrap().0, "setVolume");
    p.event("onVolumeChanged", &json!({"volume": 42, "muted": true}));
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"], "confirmed");
}
#[test]
fn ad_mute_confirmation_counts_once_only_for_matching_episode() {
    let mut p=aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().0,"setVolume");
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"],1);
    assert_eq!(p.state.lock().unwrap()["auto_mute_confirm_scope"],"advertisement");
    // Same dispatch followed by an ad-end before acknowledgement: there
    // is no proof the speaker was muted during that ad; don't invent it.
    let mut p=aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    p.event("adPlaying",&json!({"adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().0,"setVolume");
    p.event("onAdStateChange",&json!({"adState":0}));
    assert!(p.ad_started.is_none());
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"],0);
    assert_eq!(p.state.lock().unwrap()["auto_mute_confirm_scope"],"prior_ad");
}
#[test]
fn aggressive_pre_mute_counts_actual_ads_once_without_ad_latency() {
    let mut p=aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"],0);
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
    assert_eq!(p.session.public()["ad_mutes"],1);
    assert!(p.state.lock().unwrap()["ad_mute_ms"].is_null());
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],1);
    p.event("adPlaying",&json!({"adVideoId":"01234567891","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],2);
    assert!(p.state.lock().unwrap()["ad_mute_ms"].is_null());
}
#[test]
fn ad_credit_requires_full_fresh_same_epoch_evidence() {
    for scenario in 0..5 {
        let mut p=aggressive_tv();
        p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
        p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
        if scenario == 0 {
            // The TV was already muted by the viewer.
            p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        } else {
            assert_eq!(p.tick().unwrap().0,"setVolume");
            if scenario == 1 {
                p.event("onVolumeChanged",&json!({"muted":true}));
            } else {
                p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                match scenario {
                    2 => p.mute_credit_at=Some(Instant::now()-Duration::from_secs(6)),
                    3 => {p.reset();p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));}
                    4 => {p.event("onVolumeChanged",&json!({"volume":43}));}
                    _ => unreachable!(),
                }
            }
        }
        p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1}));
        assert_eq!(p.session.public()["ad_mutes"],0,"scenario {scenario}");
    }
}
#[test]
fn late_non_ad_ack_credits_current_ad_only_on_full_match() {
    let mut p=aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
    p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
    assert_eq!(p.tick().unwrap().0,"setVolume");
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1}));
    p.event("onVolumeChanged",&json!({"muted":true}));
    assert!(p.mute_sent.is_none());
    assert_eq!(p.session.public()["ad_mutes"],0);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"],1);
    let s=p.state.lock().unwrap();
    assert_eq!(s["auto_mute_confirm_scope"],"non_ad");
    assert!(s["ad_mute_ms"].is_null());
}
#[test]
fn functional_partial_ack_clears_dispatch_but_stat_credit_waits_for_full_sample() {
    for expired in [false,true] {
        let mut p=aggressive_tv();
        p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
        p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
        assert_eq!(p.tick().unwrap().0,"setVolume");
        p.event("onVolumeChanged",&json!({"muted":true}));
        assert!(p.mute_sent.is_none(),"retain functional acknowledgement semantics");
        assert!(p.owned);
        assert_eq!(p.session.public()["ad_mutes"],0);
        let timing=p.state.lock().unwrap()["ad_mute_ms"].clone();
        assert!(timing.is_u64());
        if expired {
            p.mute_credit_pending_at=Some(Instant::now()-Duration::from_secs(6));
        }
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        assert_eq!(p.session.public()["ad_mutes"],if expired {0} else {1});
        assert_eq!(p.state.lock().unwrap()["ad_mute_ms"],timing);
    }
}
#[test]
fn disconnect_or_retry_invalidates_pending_and_confirmed_stat_credit() {
    for pending in [false,true] {
        for retry in [false,true] {
            let mut p=aggressive_tv();
            p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
            p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
            assert_eq!(p.tick().unwrap().0,"setVolume");
            if !pending {
                p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
            }
            if retry {p.set_retry(1,1000,"network_error");}
            else {p.disconnect("network_error");}
            p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1}));
            p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
            assert_eq!(p.session.public()["ad_mutes"],0);
        }
    }
}
#[test]
fn prior_ad_ack_can_credit_only_the_current_covered_ad() {
    let mut p=aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().0,"setVolume");
    p.event("adPlaying",&json!({"adVideoId":"01234567891","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],0);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"],1);
    {
        let s=p.state.lock().unwrap();
        assert_eq!(s["auto_mute_confirm_scope"],"prior_ad");
        assert!(s["ad_mute_ms"].is_null());
    }
    p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    p.event("adPlaying",&json!({"adVideoId":"01234567892","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],1);
}
#[test]
fn disabled_statistics_never_retroactively_counts_covered_ad() {
    let mut p=aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("0");
    p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
    assert_eq!(p.tick().unwrap().0,"setVolume");
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],0);
    p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],0);
    p.event("adPlaying",&json!({"adVideoId":"01234567891","adState":1}));
    assert_eq!(p.session.public()["ad_mutes"],1);
}
// Combined user journeys complement existing focused tests. All ad ends are
// untagged, as in the existing Lounge fixtures. No actor identity is assumed.
#[test]
fn regression_two_skips_one_mute_is_valid_without_manual_control() {
    let mut p = aggressive_tv();
    p.state.lock().unwrap()["policy_overrides"]["statistics"] = json!("1");
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    // An immediate skip may legitimately complete before a mute.
    p.event("adPlaying", &json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
    assert_eq!(p.tick().unwrap().0, "skipAd");
    assert!(!p.owned);
    p.event("onAdStateChange", &json!({"adState":1082}));
    assert_eq!(p.session.public()["ad_skips"], 1);
    assert_eq!(p.session.public()["ad_mutes"], 0);
    // A repeated notification before any new ad cannot double-count.
    p.event("onAdStateChange", &json!({"adState":1082}));
    assert_eq!(p.session.public()["ad_skips"], 1);
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":31}));
    // A second ad is muted before its skip becomes available.
    p.event("adPlaying", &json!({"adVideoId":"01234567891","adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap(), (String::from("setVolume"), json!({"volume":42,"muted":true})));
    assert_eq!(p.session.public()["ad_mutes"], 0);
    p.event("onVolumeChanged", &json!({"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"], 0);
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"], 1);
    assert!(!p.ad.as_ref().unwrap().manual);
    p.event("onAdStateChange", &json!({"isSkipEnabled":true}));
    assert_eq!(p.tick().unwrap().0, "skipAd");
    p.event("onAdStateChange", &json!({"adState":1082}));
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":32}));
    assert_eq!(p.tick().unwrap().1, json!({"volume":42,"muted":false}));
    p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
    assert!(!p.owned && p.restore.is_none() && !p.audio_suppressed);
    assert_eq!(p.session.public()["ad_skips"], 2);
    assert_eq!(p.session.public()["ad_mutes"], 1);
}

#[test]
fn regression_unknown_mute_delivery_then_receiver_sample_preserves_recovery() {
    for mode in ["normal", "aggressive"] {
        for early in [false, true] {
            let mut p = aggressive_tv();
            set_mode(&mut p, mode);
            {
                let mut s = p.state.lock().unwrap();
                s["policy_overrides"]["statistics"] = json!("1");
                s["policy_overrides"]["early_audio_restore"] = json!(if early {"1"} else {"0"});
            }
            p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
            p.event("adPlaying", &json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
            assert_eq!(p.tick().unwrap().1, json!({"volume":42,"muted":true}));
            // The response might have been lost after the TV applied the write.
            p.auto_command_failed("setVolume");
            assert!(p.owned, "do not abandon possible owned mute");
            assert_eq!(p.state.lock().unwrap()["ad_mute_reason"], "transport_failed");
            p.event("onVolumeChanged", &json!({"volume":42,"muted":true}));
            assert_eq!(p.session.public()["ad_mutes"], 0, "no credit without pending confirmation");
            assert!(p.state.lock().unwrap()["auto_mute_confirm_ms"].is_null());
            assert!(!p.ad.as_ref().unwrap().manual);
            // A complete buffering frame cannot restore over an observed ad.
            p.event("nowPlaying", &json!({"state":3,"videoId":"abcdefghijk","currentTime":30,"duration":120}));
            assert!(p.in_ad());
            assert!(p.tick().is_none());
            p.event("onAdStateChange", &json!({"adState":0}));
            p.event("nowPlaying", &json!({"state":3,"videoId":"abcdefghijk"}));
            assert!(p.tick().is_none(), "incomplete buffering does not qualify even in early mode");
            p.event("nowPlaying", &json!({"state":3,"videoId":"abcdefghijk","currentTime":31,"duration":120}));
            if !early {
                assert!(p.tick().is_none());
                p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":32}));
            }
            assert_eq!(p.tick().unwrap().1, json!({"volume":42,"muted":false}));
            p.event("onVolumeChanged", &json!({"volume":42,"muted":false}));
            assert!(!p.owned && p.restore.is_none() && !p.audio_suppressed);
            assert_eq!(p.session.public()["ad_mutes"], 0);
        }
    }
}

#[test]
fn regression_unknown_restore_delivery_and_late_ack_in_next_ad_is_not_manual() {
    let mut p = restore_dispatched();
    p.state.lock().unwrap()["policy_overrides"]["statistics"] = json!("1");
    // The outgoing unmute may have arrived despite a lost response.
    p.auto_command_failed("setVolume");
    p.event("adPlaying", &json!({"adVideoId":"11234567890","isSkipEnabled":false}));
    assert!(p.restore.is_none() && p.owned);
    assert!(p.tick().is_none(), "still observed muted");
    p.event("onVolumeChanged", &json!({"volume":40,"muted":false}));
    assert!(p.owned && !p.audio_suppressed);
    assert!(!p.ad.as_ref().unwrap().manual, "late restore report is not a manual operation");
    // Simulate elapsed throttle time without sleeping or external devices.
    p.last_mute_at = Some(Instant::now() - Duration::from_secs(1));
    assert_eq!(p.tick().unwrap().1, json!({"volume":40,"muted":true}));
    p.event("onVolumeChanged", &json!({"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"], 0);
    p.event("onVolumeChanged", &json!({"volume":40,"muted":true}));
    p.event("onVolumeChanged", &json!({"volume":40,"muted":true}));
    assert_eq!(p.session.public()["ad_mutes"], 1);
    p.event("onAdStateChange", &json!({"adState":0}));
    p.event("nowPlaying", &json!({"state":1,"videoId":"abcdefghijk","currentTime":4}));
    assert_eq!(p.tick().unwrap().1, json!({"volume":40,"muted":false}));
    p.event("onVolumeChanged", &json!({"volume":40,"muted":false}));
    assert!(!p.owned && p.restore.is_none() && !p.audio_suppressed);
    assert_eq!(p.session.public()["ad_mutes"], 1);
    assert_eq!(p.session.public()["ad_skips"], 0);
}

#[test]
fn immediate_skip_without_owned_mute_never_credits_mute() {
    for explicit_ack in [false,true] {
        let mut p=aggressive_tv();
        p.state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
        p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":true}));
        assert_eq!(p.tick().unwrap().0,"skipAd");
        if explicit_ack {
            p.event("onAdStateChange",&json!({"adState":1082}));
        }
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":31}));
        assert_eq!(p.session.public()["ad_mutes"],0);
        assert_eq!(p.session.public()["ad_skips"],if explicit_ack {1} else {0});
    }
}
#[test]
fn non_ad_confirmation_does_not_overwrite_ad_timing_or_count() {
    let mut p=aggressive_tv();
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adCurrentTime":5,"adDuration":15,"isSkipEnabled":true}));
    assert_eq!(p.tick().unwrap().0,"skipAd");
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":31}));
    assert!(p.ad_started.is_none());
    // Simulate the exact confirmed non-ad owned mute state (the live
    // Aggressive decision populates these same fields).
    p.owned=true;p.owned_volume=Some(42);p.mute_sent=Some(Instant::now());
    p.mute_sent_ad_started=None;
    p.state.lock().unwrap()["ad_mute_ms"]=json!(123);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    let s=p.state.lock().unwrap();
    assert_eq!(s["ad_mute_ms"],123);
    assert_eq!(s["auto_mute_confirm_scope"],"non_ad");
    assert!(s["auto_mute_confirm_ms"].is_u64());
}
#[test]
fn ambiguous_idle_without_ad_end_never_releases_owned_mute() {
    let mut p=aggressive_tv();
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":30}));
    p.event("adPlaying",&json!({"adVideoId":"01234567890","adState":1,"isSkipEnabled":false}));
    assert_eq!(p.tick().unwrap().0,"setVolume");
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.ad.as_mut().unwrap().epoch_started=Instant::now()-Duration::from_secs(7);
    for _ in 0..2 {
        p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
        assert!(p.in_ad() && p.owned);
        assert!(!p.tick().is_some_and(|(cmd,args)|cmd=="setVolume"&&args["muted"]==false));
    }
    // Positive main evidence, not an empty status, settles the old ad.
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":31}));
    assert!(!p.in_ad());
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
}
#[test]
fn p0_strong_known_main_transition_after_skip_finishes_ad_without_end_event() {
    let mut p = aggressive_tv();
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 30}));
    p.event("adPlaying", &json!({"adVideoId": "01234567890", "adCurrentTime": 5, "adDuration": 15, "isSkipEnabled": true}));
    assert_eq!(p.tick().unwrap().0, "skipAd");
    // No onAdStateChange end frame; known main Playing is enough
    // after our skip, without waiting for the reorder guard.
    p.event("nowPlaying", &json!({"state": 1, "videoId": "abcdefghijk", "currentTime": 31}));
    assert!(!p.in_ad());
    assert!(p.ad_started.is_none(), "finished ad must not block handoff or contaminate later mute timing");
}

#[test]
fn debug_capture_offline_blocks_handoff_until_explicit_stop() -> Result<()> {
    let state=Arc::new(Mutex::new(json!({"connection":"disconnected","command_pending":false})));
    let p=Player::new(state,PathBuf::from("/nonexistent/test"),json!({}),0.)?;
    assert!(p.handoff_trial_clean());
    let h=p.debug_handle();assert!(h.lock().unwrap().start().is_ok());
    assert!(!p.handoff_trial_clean());
    h.lock().unwrap().stop();assert!(p.handoff_trial_clean());
    Ok(())
}
#[test]
fn quiesce_trial_player_private_ownership_survives_reset_and_blocks_park() -> Result<()> {
    let state=Arc::new(Mutex::new(json!({"connection":"disconnected","command_pending":false})));
    let mut p=Player::new(state.clone(),PathBuf::from("/nonexistent/test"),json!({}),0.)?;
    assert!(p.handoff_trial_clean());
    p.owned=true;
    p.owned_volume=Some(42);
    p.mute_sent=Some(Instant::now());
    p.restore=Some(Restore{since:Instant::now(),attempts:1,last_sent:Some(Instant::now()),
        volume_seq_at_send:0,volume:42,shared_wait:None});
    assert!(!p.handoff_trial_clean());
    p.reset(); // public mute flag cleared, but owned-mute recovery retained
    assert_eq!(state.lock().unwrap()["muted"],false);
    assert!(p.owned && p.restore_until.is_some());
    assert!(!p.handoff_trial_clean());
    p.clear_owned();
    assert!(p.handoff_trial_clean());
    state.lock().unwrap()["command_pending"]=json!(true);
    assert!(!p.handoff_trial_clean());
    p.reset();
    assert_eq!(state.lock().unwrap()["command_status"],"failed");
    assert!(p.handoff_trial_clean()); // caller MUST retain pre-reset failure
    let (_tx,rx)=mpsc::channel();
    p.lookup=Some(rx);
    assert!(!p.handoff_trial_clean());
    p.lookup=None;
    p.pending_video="example".into();
    assert!(!p.handoff_trial_clean());
    Ok(())
}

#[cfg(test)]
#[test]
fn undo_command_uses_only_stored_target_and_safe_bounds(){
    let mut s=json!({"position_known":true,"ad_active":false,"undo_segment_available":true,"_undo_segment_target":12.5,"seek_start":0,"seek_end":100});
    let (name,args)=command(&s,&json!({"action":"undo_segment","value":99})).unwrap();
    assert_eq!(name,"seekTo");assert_eq!(args["newTime"],12.5);
    s["ad_active"]=json!(true);assert!(command(&s,&json!({"action":"undo_segment"})).is_err());
    s["ad_active"]=json!(false);s["undo_segment_available"]=json!(false);assert!(command(&s,&json!({"action":"undo_segment"})).is_err());
}

#[cfg(test)]
#[test]
fn controller_self_requires_exact_unique_session_id(){
 let mut p=auto_mute_player();let own="PRIVATE-LOCAL-CONTROLLER";
 let d=json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","id":own,"name":"SponsorBlockTV"},{"type":"REMOTE_CONTROL","id":"PHONE-PRIVATE","name":"SponsorBlockTV"},{"type":"REMOTE_CONTROL","name":"SponsorBlockTV"}]});
 p.event_from_session("loungeStatus",&d,Some(own));
 {let s=p.state.lock().unwrap();assert_eq!(s["controller_count"],3);assert_eq!(s["controllers"][0]["self"],true);assert_eq!(s["controllers"][1]["self"],false);assert_eq!(s["controllers"][2]["self"],false);assert!(!s["controllers"].to_string().contains(own));assert!(!s["controllers"].to_string().contains("PHONE-PRIVATE"));}
 p.event_from_session("loungeStatus",&json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","id":own,"name":own},{"type":"REMOTE_CONTROL","id":own,"name":"Other"}]}),Some(own));
 assert!(p.state.lock().unwrap()["controllers"].as_array().unwrap().iter().all(|x|x["self"]==false));
 p.event("loungeStatus",&d);assert!(p.state.lock().unwrap()["controllers"].as_array().unwrap().iter().all(|x|x["self"]==false));
}

#[cfg(test)]
#[test]
fn external_controller_kind_is_reported_only_in_proven_roster(){
 let mut p=auto_mute_player();let own="PRIVATE-LOCAL-CONTROLLER";
 let d=json!({"devices":[{"type":"LOUNGE_SCREEN","clientName":"android"},
  {"type":"REMOTE_CONTROL","id":own,"name":"SponsorBlockTV","clientName":"ios"},
  {"type":"REMOTE_CONTROL","id":"PRIVATE-PHONE","name":"Controller","app":"web","clientName":"ios"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"ANDROID"},
  {"type":"REMOTE_CONTROL","name":"ios","clientName":"unknown","app":"web"},
  {"type":"REMOTE_CONTROL","name":"ios","clientName":"web"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"iPadOS"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"desktop"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"Windows","app":"web"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"macOS"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"linux"},
  {"type":"REMOTE_CONTROL","name":"ios","clientName":"PRIVATE-TOKEN"},
  {"type":"REMOTE_CONTROL","name":"ios","clientName":" ios"},
  {"type":"REMOTE_CONTROL","name":"ios","clientName":{"os":"ios"}},
  {"type":"REMOTE_CONTROL","name":"Android","app":"PRIVATE-APP"},
  {"type":"REMOTE_CONTROL","name":"Controller","app":"WEB"},
  {"type":"REMOTE_CONTROL","name":"Controller","clientName":"other","app":"web"},
  {"type":"REMOTE_CONTROL","name":"web","clientName":{},"app":"web"},
  {"type":"REMOTE_CONTROL","name":"web","clientName":"bad\nlabel","app":"web"},
  {"type":"REMOTE_CONTROL","name":"web","app":"web "}]});
 p.event_from_session("loungeStatus",&d,Some(own));
 {
  let s=p.state.lock().unwrap();let rows=s["controllers"].as_array().unwrap();
  assert_eq!(s["controller_count"],19);assert_eq!(rows.len(),19);
  assert_eq!(rows[0],json!({"name":"SponsorBlockTV","self":true}));
  assert_eq!(rows[1],json!({"name":"Controller","self":false,"client_kind":"mobile"}));
  assert_eq!(rows[2]["client_kind"],"mobile");
  assert_eq!(rows[3]["client_kind"],"web");assert_eq!(rows[4]["client_kind"],"web");
  assert_eq!(rows[5]["client_kind"],"mobile");
  assert!(rows[6..10].iter().all(|r|r["client_kind"]=="desktop"));
  assert!(rows[10..14].iter().all(|r|r.get("client_kind").is_none()));
  assert_eq!(rows[14]["client_kind"],"web");assert_eq!(rows[15]["client_kind"],"web");
  assert!(rows[16..].iter().all(|r|r.get("client_kind").is_none()));
  assert!(!s["controllers"].to_string().contains("PRIVATE"));
 }
 p.event("loungeStatus",&d);
 assert!(p.state.lock().unwrap()["controllers"].as_array().unwrap().iter().all(|r|r.get("client_kind").is_none()));
 p.event_from_session("loungeStatus",&json!({"devices":[{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","id":own,"clientName":"ios"},{"type":"REMOTE_CONTROL","id":own,"clientName":"android"}]}),Some(own));
 assert!(p.state.lock().unwrap()["controllers"].as_array().unwrap().iter().all(|r|r.get("client_kind").is_none()));
}

// Reconnect grace regression: first successful receiver evidence at the
// tail of the original 120s window, then complete proof after its expiry.
// No network or wall-clock sleep; shift both absolute deadlines together.
#[cfg(test)]
fn reconnect_grace_roster(p:&mut Player, kind:&str){
    let roster=match kind{
        "exact"=>json!([{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","id":"controller"}]),
        "multi"=>json!([{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","id":"controller"},{"type":"REMOTE_CONTROL","id":"other"}]),
        "ambiguous"=>json!([{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","id":"other"}]),
        _=>json!([{"type":"LOUNGE_SCREEN"}]),
    };
    p.event_from_session("loungeStatus",&json!({"devices":roster}),Some("controller"));
}
#[cfg(test)]
fn reconnect_grace_episode(ack:&str)->Player{
    let mut p=auto_mute_player();set_mode(&mut p,"aggressive");
    {
        let mut s=p.state.lock().unwrap();
        s["policy_overrides"]["early_audio_restore"]=json!("1");
        s["policy_overrides"]["skip_sponsorblock"]=json!("0");
        s["policy_overrides"]["auto_play"]=json!("0");
    }
    reconnect_grace_roster(&mut p,"exact");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":false}),Some("controller"));
    p.event_from_session("nowPlaying",&json!({"state":-1,"videoId":""}),Some("controller"));
    let (cmd,args)=p.tick().unwrap();
    assert_eq!(cmd,"setVolume");assert_eq!(args,json!({"volume":42,"muted":true}));
    let ticket=p.take_control_write_ticket().unwrap();
    if ack!="selected_only"{p.observe_auto_queued(&cmd,Some(true));}
    drop(ticket);if ack!="selected_only"{p.observe_auto_transport(true,true);}
    match ack{
        "confirmed"|"selected_only"=>p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":true}),Some("controller")),
        "partial"=>p.event_from_session("onVolumeChanged",&json!({"muted":true}),Some("controller")),
        _=>(),
    }
    assert_eq!(p.recovery_mute_confirmed,ack=="confirmed");
    p
}
#[cfg(test)]
fn reconnect_grace_owned(ack:&str)->Player{
    let mut p=reconnect_grace_episode(ack);
    p.disconnect("network_error");p.reset();
    assert!(p.restore_until.is_some()&&p.owned);
    p
}
#[cfg(test)]
fn reconnect_grace_near(p:&mut Player){
    let original=Instant::now()+Duration::from_secs(1);
    p.restore_until=Some(original); // remaining ~1s at t=119s
    p.event_from_session("onVolumeChanged",&json!({"muted":true}),Some("controller"));
    assert_eq!(p.restore_until,Some(original));
}
#[cfg(test)]
fn reconnect_grace_past(p:&mut Player){
    // Model proof arriving 20ms after the old deadline. Preserve the
    // exact 15s cap relation only if the actual admission created it.
    let original=Instant::now()-Duration::from_millis(20);
    if let Some(cap)=p.recovery_grace_until{
        assert_eq!(cap,p.restore_until.unwrap()+Duration::from_secs(15));
        p.recovery_grace_until=Some(original+Duration::from_secs(15));
    }
    p.restore_until=Some(original);
}
#[cfg(test)]
fn reconnect_grace_main(p:&mut Player,volume:i64){
    p.event_from_session("onVolumeChanged",&json!({"volume":volume,"muted":true}),Some("controller"));
    p.event_from_session("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":3}),Some("controller"));
}
#[test]
fn reconnect_grace_at_119s_waits_for_exact_full_main_and_no_early_restore(){
    let mut p=reconnect_grace_owned("confirmed");
    reconnect_grace_near(&mut p);assert!(p.recovery_grace_until.is_some());assert!(p.recovery_grace_used);
    reconnect_grace_past(&mut p);
    reconnect_grace_roster(&mut p,"exact");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":true}),Some("controller"));
    p.event_from_session("nowPlaying",&json!({"state":3,"videoId":"abcdefghijk","currentTime":0}),Some("controller"));
    assert!(p.tick().is_none(),"early restore must never use grace");
    p.event_from_session("onVolumeChanged",&json!({"volume":42}),Some("controller"));
    p.event_from_session("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":1}),Some("controller"));
    assert!(p.tick().is_none(),"partial update invalidates full proof");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":true}),Some("controller"));
    let (cmd,args)=p.tick().expect("fresh matching main may restore within the one-shot cap");
    assert_eq!(cmd,"setVolume");assert_eq!(args,json!({"volume":42,"muted":false}));
    let ticket=p.take_control_write_ticket().unwrap();p.observe_auto_queued(&cmd,Some(false));drop(ticket);
    p.observe_auto_transport(true,true);
    assert!(p.tick().is_none(),"do not dispatch duplicate without fresh post-send proof");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":false}),Some("controller"));
    assert!(!p.owned);assert!(p.recovery_grace_until.is_none());assert!(p.tick().is_none());
}
#[test]
fn reconnect_grace_fractional_or_malformed_audio_veto_is_irrevocable(){
    // Past the original deadline, a later matching full report cannot
    // repair an explicitly contradictory sample from this ownership episode.
    for bad in [
        json!({"volume":42.5,"muted":true}),
        json!({"volume":"not numeric"}),
        json!({"volume":101,"muted":true}),
        json!({"volume":42,"muted":"unknown"}),
    ]{
        let mut p=reconnect_grace_owned("confirmed");
        reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);
        reconnect_grace_roster(&mut p,"exact");
        p.event_from_session("onVolumeChanged",&bad,Some("controller"));
        assert!(p.recovery_grace_used);
        assert!(!p.recovery_mute_confirmed);
        assert!(p.recovery_grace_until.is_none());
        reconnect_grace_main(&mut p,42);
        assert!(p.tick().is_none(),"later matching sample must not clear veto: {bad}");
        assert!(!p.owned);
    }
    // Also veto grace if the contradictory sample preceded the disconnect;
    // the ordinary 120s policy is not tightened before its old deadline.
    let mut p=reconnect_grace_episode("confirmed");
    p.event_from_session("onVolumeChanged",&json!({"volume":42.5,"muted":true}),Some("controller"));
    assert!(p.owned);assert!(p.recovery_grace_used);
    assert!(p.recovery_grace_until.is_none());
    p.disconnect("network_error");p.reset();reconnect_grace_near(&mut p);
    assert!(p.recovery_grace_until.is_none());
    reconnect_grace_past(&mut p);reconnect_grace_roster(&mut p,"exact");
    reconnect_grace_main(&mut p,42);assert!(p.tick().is_none());assert!(!p.owned);
}
#[test]
fn reconnect_grace_old_restore_ack_during_ad_is_not_new_mute_proof(){
    let mut p=reconnect_grace_episode("confirmed");
    p.event_from_session("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":3}),Some("controller"));
    let (cmd,args)=p.tick().expect("core-owned mute restores on main");
    assert_eq!(args,json!({"volume":42,"muted":false}));
    let ticket=p.take_control_write_ticket().unwrap();p.observe_auto_queued(&cmd,Some(false));
    drop(ticket);p.observe_auto_transport(true,true);
    // New ad before the old restore ACK. Legacy intentionally retains
    // owned so it can re-mute the next ad; do not inherit candidate proof.
    p.event_from_session("adPlaying",&json!({"adVideoId":"11234567890","isSkipEnabled":false}),Some("controller"));
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":false}),Some("controller"));
    assert!(p.owned,"preserve legacy back-to-back ad re-mute");
    assert!(!p.recovery_mute_admitted&&!p.recovery_mute_confirmed);
    assert!(p.recovery_grace_used);
    // Disconnect before core has admitted and confirmed a new mute.
    p.disconnect("network_error");p.reset();
    reconnect_grace_near(&mut p);assert!(p.recovery_grace_until.is_none());
    reconnect_grace_past(&mut p);reconnect_grace_roster(&mut p,"exact");
    reconnect_grace_main(&mut p,42);assert!(p.tick().is_none(),"later pre-muted receiver cannot borrow old ownership");
    assert!(!p.owned);
}
#[test]
fn reconnect_grace_manual_dispatch_ack_between_selects_vetoes_extension(){
    let mut p=reconnect_grace_owned("confirmed");reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);
    reconnect_grace_roster(&mut p,"exact");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":true}),Some("controller"));
    p.event_from_session("nowPlaying",&json!({"state":2,"videoId":"abcdefghijk","currentTime":3}),Some("controller"));
    p.state.lock().unwrap()["command_pending"]=json!(true);
    let cmd=p.manual(json!({"action":"play"})).expect("validated manual dispatch");
    assert_eq!(cmd.0,"play");assert!(p.owned,"legacy non-audio dispatch preserves ownership");
    let ticket=p.take_control_write_ticket().unwrap();drop(ticket);p.delivered(true);
    p.event_from_session("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","currentTime":3}),Some("controller"));
    assert!(p.pending.is_none());assert_eq!(p.state.lock().unwrap()["command_pending"],false);
    assert_eq!(p.state.lock().unwrap()["command_status"],"sent");
    assert!(p.recovery_grace_used);assert!(p.recovery_grace_until.is_none());
    reconnect_grace_main(&mut p,42);
    assert!(p.tick().is_none(),"complete local command between selectors must still veto grace");
    assert!(!p.owned);
    // Rejected command never reached dispatch and must not consume grace.
    let mut p=reconnect_grace_owned("confirmed");reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);
    reconnect_grace_roster(&mut p,"exact");
    p.state.lock().unwrap()["command_pending"]=json!(true);
    assert!(p.manual(json!({"action":"invalid"})).is_none());
    assert!(p.recovery_grace_until.is_some());
    reconnect_grace_main(&mut p,42);
    assert_eq!(p.tick().unwrap().1,json!({"volume":42,"muted":false}));
}
#[test]
fn reconnect_grace_late_or_ambiguous_mute_never_extends(){
    for ack in ["transport_only","partial","selected_only"]{
        let mut p=reconnect_grace_owned(ack);
        reconnect_grace_near(&mut p);assert!(p.recovery_grace_until.is_none());
        reconnect_grace_past(&mut p);reconnect_grace_roster(&mut p,"exact");reconnect_grace_main(&mut p,42);
        assert!(p.tick().is_none());assert!(!p.owned);
    }
    let mut p=reconnect_grace_owned("confirmed");
    p.restore_until=Some(Instant::now()-Duration::from_secs(1));
    reconnect_grace_roster(&mut p,"exact");reconnect_grace_main(&mut p,42);
    assert!(p.recovery_grace_until.is_none());assert!(p.tick().is_none());assert!(!p.owned);
    assert_eq!(p.state.lock().unwrap()["audio_recovery_status"],"unresolved_after_reconnect");
    p.event_from_session("onVolumeChanged",&json!({"muted":false}),Some("controller"));
    assert_eq!(p.state.lock().unwrap()["audio_recovery_status"],"unresolved_after_reconnect");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":false}),Some("controller"));
    assert!(p.state.lock().unwrap().get("audio_recovery_status").is_none());
}
#[test]
fn reconnect_grace_ambiguous_or_external_control_never_unmutes(){
    for kind in ["multi","ambiguous","no_controller"]{
        let mut p=reconnect_grace_owned("confirmed");reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);
        reconnect_grace_roster(&mut p,kind);reconnect_grace_main(&mut p,42);
        assert!(p.tick().is_none(),"ambiguous roster {kind}");assert!(!p.owned);
        reconnect_grace_roster(&mut p,"exact");assert!(p.tick().is_none());
    }
    let mut p=reconnect_grace_owned("confirmed");reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);
    reconnect_grace_main(&mut p,42);assert!(p.tick().is_none(),"no confirmed roster yet");
    reconnect_grace_roster(&mut p,"exact");reconnect_grace_main(&mut p,30);
    assert!(p.tick().is_none(),"a new volume revokes the episode");assert!(!p.owned);
    let mut p=reconnect_grace_owned("confirmed");reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);
    reconnect_grace_roster(&mut p,"exact");
    p.event_from_session("onVolumeChanged",&json!({"volume":42,"muted":false}),Some("controller"));
    reconnect_grace_main(&mut p,42);assert!(p.tick().is_none(),"external unmute then mute is not our ownership");
}
#[test]
fn reconnect_grace_pending_policy_reset_and_cap_are_fail_closed(){
    let mut p=reconnect_grace_owned("confirmed");
    p.state.lock().unwrap()["command_pending"]=json!(true);
    reconnect_grace_near(&mut p);assert!(p.recovery_grace_until.is_none());
    let mut p=reconnect_grace_owned("confirmed");
    p.state.lock().unwrap()["command_pending"]=json!(true);
    p.reset();assert!(!p.recovery_mute_confirmed);
    reconnect_grace_near(&mut p);assert!(p.recovery_grace_until.is_none());
    let mut p=reconnect_grace_owned("confirmed");
    let state=p.state.clone();let ticket=p.control_writes.reserve(&mut state.lock().unwrap());
    p.reset();assert!(!p.recovery_mute_confirmed);drop(ticket);
    reconnect_grace_near(&mut p);assert!(p.recovery_grace_until.is_none());
    let mut p=reconnect_grace_owned("confirmed");
    p.restore_until=Some(Instant::now()+Duration::from_secs(1));
    p.event("onVolumeChanged",&json!({"muted":true})); // no bound session identity
    assert!(p.recovery_grace_until.is_none());
    let mut p=reconnect_grace_owned("confirmed");
    reconnect_grace_near(&mut p);reconnect_grace_past(&mut p);reconnect_grace_roster(&mut p,"exact");
    set_mode(&mut p,"normal");reconnect_grace_main(&mut p,42);assert!(p.tick().is_none());assert!(!p.owned);
    let mut p=reconnect_grace_owned("confirmed");
    reconnect_grace_near(&mut p);let original=p.restore_until;
    assert!(p.recovery_grace_used);p.disconnect("network_error");p.reset();
    assert_eq!(p.restore_until,original);assert!(p.recovery_grace_until.is_none());assert!(p.recovery_grace_used);
    p.event_from_session("onVolumeChanged",&json!({"muted":true}),Some("controller"));
    assert_eq!(p.restore_until,original);assert!(p.recovery_grace_until.is_none());
    reconnect_grace_past(&mut p);reconnect_grace_roster(&mut p,"exact");reconnect_grace_main(&mut p,42);
    assert!(p.tick().is_none());assert!(!p.owned);
    let mut p=reconnect_grace_owned("confirmed");reconnect_grace_near(&mut p);
    // Beyond the cap itself, even valid complete proof must never restore.
    let cap=Instant::now()-Duration::from_millis(1);
    p.restore_until=Some(cap-Duration::from_secs(15));p.recovery_grace_until=Some(cap);
    reconnect_grace_roster(&mut p,"exact");reconnect_grace_main(&mut p,42);
    assert!(p.tick().is_none());assert!(!p.owned);
}


// Independent controller x auto-mute behavior characterization.
// Test-only: no production policy change, network, or real TV commands.
#[cfg(test)]
fn matrix_roster(p:&mut Player,count:usize){
    let mut rows=vec![json!({"type":"LOUNGE_SCREEN"})];
    for i in 0..count{rows.push(json!({"type":"REMOTE_CONTROL","id":format!("matrix-{i}"),"name":format!("Controller {i}")}));}
    p.event_from_session("loungeStatus",&json!({"devices":rows}),Some("matrix-0"));
}
#[cfg(test)]
fn matrix_player(controller:&str,mode:&str,count:usize,muted:bool)->Player{
    let mut p=auto_mute_player();set_mode(&mut p,mode);
    p.state.lock().unwrap()["policy_overrides"]["controller_mode"]=json!(controller);
    matrix_roster(&mut p,count);
    p.event("onVolumeChanged",&json!({"volume":42,"muted":muted}));
    p
}
#[cfg(test)]
fn matrix_ad(p:&mut Player,skip:bool,ad:&str){
    p.event("adPlaying",&json!({"adState":1,"adVideoId":ad,"isSkipEnabled":skip,"isSkippable":skip,"adCurrentTime":1,"adDuration":30}));
}
#[cfg(test)]
fn matrix_main(p:&mut Player,state:i64){
    p.event("nowPlaying",&json!({"state":state,"videoId":"abcdefghijk","currentTime":2,"duration":120}));
}
#[cfg(test)]
fn matrix_can_mute(controller:&str,mode:&str,count:usize)->bool{
    controller!="passive"&&mode!="off"&&!(controller=="cooperative"&&count>1)&&
        (mode!="aggressive"||count==1)
}
#[cfg(test)]
fn matrix_is_volume(action:&Option<(String,Value)>,muted:bool)->bool{
    action.as_ref().is_some_and(|(cmd,args)|cmd=="setVolume"&&args["muted"]==muted)
}
#[test]
fn controller_mute_matrix_ad_startup_skip_restore(){
    for controller in ["cooperative","standard","passive"]{
        for mode in ["off","normal","aggressive"]{
            for count in [1,2,3]{
                let eligible=matrix_can_mute(controller,mode,count);
                let context=format!("{controller}/{mode}/roster={count}");
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,1);
                matrix_ad(&mut p,false,"01234567890");
                let action=p.tick();
                assert_eq!(matrix_is_volume(&action,true),eligible,"ad mute {context}: {action:?}");
                if eligible{
                    assert!(p.owned);
                    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                    p.event("onAdStateChange",&json!({"adState":0}));
                    matrix_main(&mut p,3);
                    assert!(!matrix_is_volume(&p.tick(),false),"default no early restore {context}");
                    matrix_main(&mut p,2);
                    assert_eq!(matrix_is_volume(&p.tick(),false),mode=="normal","paused restore {context}");
                    if mode=="normal"{p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));}
                    matrix_main(&mut p,1);
                    assert_eq!(matrix_is_volume(&p.tick(),false),mode=="aggressive","playing restore {context}");
                    if mode=="aggressive"{p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));}
                    assert!(!p.owned,"ownership released {context}");
                }else{assert!(!p.owned,"never own blocked mute {context}");}
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,3);
                assert_eq!(matrix_is_volume(&p.tick(),true),eligible&&mode=="aggressive","starting {context}");
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,1);matrix_ad(&mut p,true,"01234567890");
                let action=p.tick();
                assert_eq!(action.as_ref().is_some_and(|(cmd,_)|cmd=="skipAd"),controller!="passive","native skip independence {context}: {action:?}");
            }
        }
    }
}
#[test]
fn controller_mute_matrix_premute_and_manual_override(){
    for controller in ["cooperative","standard","passive"]{
        for mode in ["off","normal","aggressive"]{
            for count in [1,2,3]{
                let context=format!("{controller}/{mode}/roster={count}");
                let mut p=matrix_player(controller,mode,count,true);
                matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
                assert!(!matrix_is_volume(&p.tick(),true));assert!(!p.owned,"pre-muted ownership {context}");
                p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
                assert!(!matrix_is_volume(&p.tick(),false),"pre-muted restore {context}");
                if !matrix_can_mute(controller,mode,count){continue;}
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
                assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                p.event("onVolumeChanged",&json!({"volume":39,"muted":true}));
                assert_eq!(p.owned,mode=="normal","legacy Normal retains earlier volume change; Aggressive exact ownership {context}");
                p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
                let restore=p.tick();
                assert_eq!(matrix_is_volume(&restore,false),mode=="normal","normal restores new current volume {context}");
                if mode=="normal"{assert_eq!(restore.unwrap().1["volume"],39);p.event("onVolumeChanged",&json!({"volume":39,"muted":false}));}
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
                assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
                assert!(matrix_is_volume(&p.tick(),false));
                p.event("onVolumeChanged",&json!({"volume":39,"muted":true}));
                assert!(!p.owned,"both modes relinquish on actual volume intervention during restore {context}");
                assert!(!matrix_is_volume(&p.tick(),false));
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
                assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
                p.last_mute_at=Some(Instant::now()-Duration::from_secs(1));
                assert!(!p.owned);assert!(!matrix_is_volume(&p.tick(),true),"external unmute respected in same ad {context}");
            }
        }
    }
}
#[test]
fn controller_mute_matrix_roster_join_leave_owned_restore(){
    for controller in ["cooperative","standard"]{
        for mode in ["normal","aggressive"]{
            let context=format!("{controller}/{mode}");
            let mut p=matrix_player(controller,mode,1,false);
            matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
            assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
            matrix_roster(&mut p,2);
            p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
            let allowed=controller=="standard"&&mode=="normal";
            assert_eq!(matrix_is_volume(&p.tick(),false),allowed,"join before restore {context}");
            if allowed{p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));}
            else{
                assert!(p.owned,"blocked restore retains ownership {context}");
                matrix_roster(&mut p,1);
                p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                matrix_main(&mut p,1);
                assert!(matrix_is_volume(&p.tick(),false),"leave permits outstanding owned restore {context}");
                p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
            }
            assert!(!p.owned);
        }
    }
}
#[test]
fn controller_mute_matrix_uncertain_ack_and_consecutive_ads(){
    for controller in ["cooperative","standard"]{
        for mode in ["normal","aggressive"]{
            for count in [1,2]{
                if !matrix_can_mute(controller,mode,count){continue;}
                let context=format!("{controller}/{mode}/roster={count}");
                let mut p=matrix_player(controller,mode,count,false);
                matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
                assert!(matrix_is_volume(&p.tick(),true));
                p.auto_command_failed("setVolume");assert!(p.owned);
                assert_eq!(p.state.lock().unwrap()["ad_mute_reason"],"transport_failed");
                p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
                assert!(matrix_is_volume(&p.tick(),false),"uncertain mute recovery {context}");
                matrix_ad(&mut p,false,"11234567890");
                assert!(!matrix_is_volume(&p.tick(),false),"no restore over second ad {context}");
                p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
                p.last_mute_at=Some(Instant::now()-Duration::from_secs(1));
                assert!(matrix_is_volume(&p.tick(),true),"delayed ack re-mute in next ad {context}");
                p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
                assert!(matrix_is_volume(&p.tick(),false));
                p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));assert!(!p.owned);
            }
        }
    }
}
#[test]
fn controller_mute_matrix_early_identity_ownership_and_shared_guard(){
    for controller in ["cooperative","standard","passive"]{
        for mode in ["off","normal","aggressive"]{
            for count in [1,2]{
                for expected in [None,Some("abcdefghijk"),Some("ABCDEFGHIJK")]{
                    for marked in [false,true]{
                        let mut p=matrix_player(controller,mode,count,false);
                        p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"]=json!("1");
                        matrix_main(&mut p,1);
                        p.event("adPlaying",&json!({"adState":1,"adVideoId":"12345678901","contentVideoId":expected,"isSkipEnabled":false}));
                        let eligible=matrix_can_mute(controller,mode,count);
                        assert_eq!(matrix_is_volume(&p.tick(),true),eligible);
                        if eligible{p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));}
                        p.event("onAdStateChange",&json!({"adState":0}));
                        early_content_start(&mut p,"abcdefghijk",marked);
                        let expected_early=eligible&&count==1&&(!marked||expected==Some("abcdefghijk"));
                        assert_eq!(matrix_is_volume(&p.tick(),false),expected_early,
                            "early {controller}/{mode}/roster={count}/hint={expected:?}/marked={marked}");
                    }
                }
            }
        }
    }
}

#[test]
fn controller_mute_matrix_reconnect_requires_complete_owned_volume(){
    for controller in ["cooperative","standard"]{
        for mode in ["normal","aggressive"]{
            for count in [1,2]{
                if !matrix_can_mute(controller,mode,count){continue;}
                let context=format!("{controller}/{mode}/roster={count}");
                for changed in [false,true]{
                    let mut p=matrix_player(controller,mode,count,false);
                    matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
                    assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
                    p.disconnect("network_error");p.reset();
                    matrix_roster(&mut p,count);
                    p.event("onVolumeChanged",&json!({"muted":true}));
                    p.event("onVolumeChanged",&json!({"volume":42}));
                    matrix_main(&mut p,1);
                    assert!(!matrix_is_volume(&p.tick(),false),"partial reconnect sample {context}");
                    assert!(p.owned);
                    p.event("onVolumeChanged",&json!({"volume":if changed{39}else{42},"muted":true}));
                    let restore=p.tick();let can_restore=!changed||mode=="normal";
                    assert_eq!(matrix_is_volume(&restore,false),can_restore,"complete reconnect sample; Normal legacy current volume, Aggressive exact {context}");
                    if can_restore{
                        assert_eq!(restore.unwrap().1["volume"],if changed{39}else{42});
                        p.event("onVolumeChanged",&json!({"volume":if changed{39}else{42},"muted":false}));
                    }
                    assert!(!p.owned);
                }
            }
        }
    }
}
#[cfg(test)]
fn matrix_shared_wait(mode:&str)->Player{
    let mut p=matrix_player("cooperative",mode,1,false);
    matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
    assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
    assert!(matrix_is_volume(&p.tick(),false));assert!(p.restore.is_some());
    matrix_roster(&mut p,2);
    assert!(!matrix_is_volume(&p.tick(),false));
    assert!(p.owned&&p.restore.as_ref().unwrap().shared_wait.is_some()&&!p.audio_suppressed);
    p
}
#[test]
fn controller_mute_matrix_cooperative_join_during_restore_resumes_only_fresh(){
    for mode in ["normal","aggressive"]{
        let mut p=matrix_shared_wait(mode);
        let attempts=p.restore_attempts_total;
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true})); // while shared
        backdate_restore(&mut p,3000);
        matrix_roster(&mut p,1);
        assert!(!matrix_is_volume(&p.tick(),false)); // shared sample not enough
        p.event("onVolumeChanged",&json!({"muted":true}));p.event("onVolumeChanged",&json!({"volume":42}));
        matrix_main(&mut p,1);assert!(!matrix_is_volume(&p.tick(),false));
        p.event("onVolumeChanged",&json!({"volume":42.5,"muted":true}));
        assert!(!matrix_is_volume(&p.tick(),false)); // not an exact wire volume
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        p.state.lock().unwrap()["position_known"]=json!(false);
        assert!(!matrix_is_volume(&p.tick(),false));
        matrix_main(&mut p,1);
        p.state.lock().unwrap()["ad_skip_pending"]=json!(true);
        assert!(!matrix_is_volume(&p.tick(),false));
        p.state.lock().unwrap()["ad_skip_pending"]=json!(false);
        assert!(matrix_is_volume(&p.tick(),false),"fresh full volume + exact sole same Playing");
        assert_eq!(p.restore_attempts_total,attempts+1);
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));assert!(!p.owned);
    }
}
#[test]
fn controller_mute_matrix_shared_restore_rejects_manual_ack_stale_and_reconnect(){
    for mode in ["normal","aggressive"]{
        let mut p=matrix_shared_wait(mode);
        p.event("onVolumeChanged",&json!({"volume":39,"muted":true}));
        assert!(!p.owned&&p.restore.is_none());
        matrix_roster(&mut p,1);matrix_main(&mut p,1);assert!(!matrix_is_volume(&p.tick(),false));
        let mut p=matrix_shared_wait(mode);
        p.event("onVolumeChanged",&json!({"volume":42,"muted":false})); // delayed own ACK while shared
        assert!(!p.owned&&p.restore.is_none());matrix_roster(&mut p,1);matrix_main(&mut p,1);
        assert!(!matrix_is_volume(&p.tick(),false));
        let mut p=matrix_shared_wait(mode);
        matrix_roster(&mut p,1);matrix_main(&mut p,1);
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        p.restore.as_mut().unwrap().shared_wait.as_mut().unwrap().playing_confirmed=Some(Instant::now()-Duration::from_secs(16));
        backdate_restore(&mut p,3000);assert!(!matrix_is_volume(&p.tick(),false));
        matrix_main(&mut p,1);assert!(matrix_is_volume(&p.tick(),false));
        let mut p=matrix_shared_wait(mode);
        matrix_roster(&mut p,1);p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        matrix_ad(&mut p,false,"11234567890");assert!(!matrix_is_volume(&p.tick(),false));
        assert!(p.restore.is_none()); // new ad cancels previous episode
        let mut p=matrix_shared_wait(mode);
        p.disconnect("network_error");p.reset();assert!(p.restore.is_none());
        matrix_roster(&mut p,1);matrix_main(&mut p,1);
        p.event("onVolumeChanged",&json!({"muted":true}));assert!(!matrix_is_volume(&p.tick(),false));
    }
}

#[test]
fn controller_mute_matrix_shared_wait_rejects_same_video_new_confirmed_cpn(){
    for mode in ["normal","aggressive"]{
        let mut p=matrix_player("cooperative",mode,1,false);
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","currentTime":2,"duration":120}));
        matrix_ad(&mut p,false,"01234567890");
        assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        p.event("onAdStateChange",&json!({"adState":0}));
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","currentTime":3,"duration":120}));
        assert!(matrix_is_volume(&p.tick(),false));
        assert_eq!(p.playback_nonce.as_ref().map(|(n,_)|n.as_str()),Some("CPNfixture_A0001"));
        matrix_roster(&mut p,2);assert!(!matrix_is_volume(&p.tick(),false));
        matrix_roster(&mut p,1);backdate_restore(&mut p,3000);
        p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
        p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","cpn":"CPNfixture_B0002","currentTime":0,"duration":120}));
        assert_eq!(p.playback_nonce.as_ref().map(|(n,_)|n.as_str()),Some("CPNfixture_B0002"));
        assert!(p.owned&&p.restore.is_none()&&p.audio_suppressed);
        assert!(!matrix_is_volume(&p.tick(),false),"new known playback instance cannot resume old shared wait");
    }
}


// Baseline characterization only: no change to mute/restore policy,
// cooldown, diagnostics, networking or runtime source.
#[cfg(test)]
fn cooldown_baseline_release(mode:&str,ad:&str)->Player{
    let mut p=matrix_player("cooperative",mode,1,false);
    p.event("nowPlaying",&json!({"state":1,"videoId":"abcdefghijk","cpn":"CPNfixture_A0001","currentTime":10,"duration":120}));
    matrix_ad(&mut p,false,ad);
    assert!(matrix_is_volume(&p.tick(),true));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.last_mute_at=Some(Instant::now());
    p.event("onAdStateChange",&json!({"adState":0}));
    matrix_main(&mut p,1);
    assert!(matrix_is_volume(&p.tick(),false));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    assert!(!p.owned);
    p
}
#[test]
fn cooldown_characterization_completed_release_new_episode_still_throttled(){
    for mode in ["normal","aggressive"]{
        let mut p=cooldown_baseline_release(mode,"01234567890");
        p.event("adPlaying",&json!({"adState":1,"adVideoId":"11234567890","contentVideoId":"abcdefghijk","isSkipEnabled":false}));
        assert!(!matrix_is_volume(&p.tick(),true),"confirmed release does not reset old 850ms cooldown");
        assert_eq!(p.state.lock().unwrap()["ad_mute_reason"],"throttle");
        let blocked=p.state.lock().unwrap()["ad_mute_blocked_count"].clone();
        assert_eq!(blocked,1);
        assert!(!matrix_is_volume(&p.tick(),true));
        assert_eq!(p.state.lock().unwrap()["ad_mute_blocked_count"],blocked,"same reason is not every blocked tick");
        p.last_mute_at=Some(Instant::now()-Duration::from_millis(850));
        assert!(matrix_is_volume(&p.tick(),true),"eligible ad now dispatches");
    }
    let mut p=cooldown_baseline_release("aggressive","01234567890");
    p.event("nowPlaying",&json!({"state":3,"videoId":"ABCDEFGHIJK","cpn":"CPNfixture_B0002","currentTime":0,"duration":120}));
    assert!(!matrix_is_volume(&p.tick(),true),"new accepted Starting inherits 750ms prior mute cooldown");
    p.last_mute_at=Some(Instant::now()-Duration::from_millis(750));
    assert!(matrix_is_volume(&p.tick(),true));
}
#[test]
fn cooldown_characterization_stale_older_ad_and_ambiguous_roster(){
    let mut p=cooldown_baseline_release("aggressive","01234567890");
    p.last_mute_at=Some(Instant::now()-Duration::from_millis(850));
    p.event("adPlaying",&json!({"adState":1,"adVideoId":"11234567890","contentVideoId":"abcdefghijk","isSkipEnabled":false}));
    assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.last_mute_at=Some(Instant::now());
    p.event("onAdStateChange",&json!({"adState":0}));matrix_main(&mut p,1);
    assert!(matrix_is_volume(&p.tick(),false));p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));
    // Delayed older A is indistinguishable from a new ad based solely on
    // a different ID than the most recently finished B. Baseline may
    // recognize an ad epoch, but cooldown prevents immediate duplicate.
    p.event("adPlaying",&json!({"adState":1,"adVideoId":"01234567890","contentVideoId":"abcdefghijk","isSkipEnabled":false}));
    assert_eq!(p.ad.as_ref().unwrap().id,"01234567890");
    assert!(!matrix_is_volume(&p.tick(),true));
    assert_eq!(p.state.lock().unwrap()["ad_mute_reason"],"throttle");
    let mut p=cooldown_baseline_release("aggressive","01234567890");
    p.event_from_session("loungeStatus",&json!({"devices":[{"type":"LOUNGE_SCREEN"},{"name":"malformed"}]}),Some("matrix-0"));
    assert!(!p.recovery_roster_exact);
    matrix_roster(&mut p,1);assert!(p.recovery_roster_exact);
    p.event("adPlaying",&json!({"adState":1,"adVideoId":"11234567890","contentVideoId":"abcdefghijk","isSkipEnabled":false}));
    assert!(!matrix_is_volume(&p.tick(),true),"old cooldown remains even after sole-roster recovery");
}
#[test]
fn cooldown_characterization_dispatch_and_confirmation_metrics_not_same(){
    let mut p=matrix_player("cooperative","normal",1,false);
    matrix_main(&mut p,1);matrix_ad(&mut p,false,"01234567890");
    // Advance virtual time by backdating existing timestamps in this
    // deterministic fixture: first dispatch at ~300ms after detection.
    p.ad_started=Some(Instant::now()-Duration::from_millis(300));
    assert!(matrix_is_volume(&p.tick(),true));
    let first=p.state.lock().unwrap()["ad_dispatch_ms"].as_u64().unwrap();
    assert!(first>=300);assert!(p.state.lock().unwrap()["ad_mute_ms"].is_null());
    // Simulate later retry at ~900ms; no receiver mute ACK yet.
    p.ad_started=Some(Instant::now()-Duration::from_millis(first+600));
    p.last_mute_at=Some(Instant::now()-Duration::from_millis(850));
    assert!(matrix_is_volume(&p.tick(),true));
    assert_eq!(p.state.lock().unwrap()["ad_dispatch_ms"],first);
    assert_eq!(p.state.lock().unwrap()["ad_mute_attempts"],2);
    // Virtual ACK at detection+1600 and last dispatch+700. Keep origin
    // correlation coherent while advancing virtual time, without sleeps.
    let now=Instant::now();
    p.ad_started=Some(now-Duration::from_millis(first+1300));
    p.mute_sent_ad_started=p.ad_started;
    p.mute_sent=Some(now-Duration::from_millis(700));
    p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    let s=p.state.lock().unwrap();
    let total=s["ad_mute_ms"].as_u64().unwrap();let latest=s["auto_mute_confirm_ms"].as_u64().unwrap();
    assert!(total>=first+1300&&latest>=700);
    assert_eq!(s["ad_dispatch_ms"],first);
    assert!(total.saturating_sub(latest)>=first+599,"latest dispatch relative to detection, not first dispatch");
    assert!(first<total-latest,"first dispatch precedes latest attempt");
}
#[test]
fn aggressive_ended_characterization_mutes_until_valid_current_or_opt_in_starting(){
    for early in [false,true]{
        for preroll in [false,true]{
            let mut p=matrix_player("cooperative","aggressive",1,false);
            p.state.lock().unwrap()["policy_overrides"]["early_audio_restore"]=json!(if early{"1"}else{"0"});
            matrix_main(&mut p,1);assert!(!matrix_is_volume(&p.tick(),true));
            p.event("nowPlaying",&json!({"state":0,"videoId":"abcdefghijk","currentTime":120,"duration":120}));
            assert!(matrix_is_volume(&p.tick(),true),"actual Ended eligible immediately");
            // Delayed pre-mute unmuted sample cannot revoke a just-sent
            // mute before its acknowledgement.
            p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));assert!(p.owned);
            p.event("nowPlaying",&json!({"state":-1,"videoId":""}));
            assert!(!matrix_is_volume(&p.tick(),true),"no duplicate while original mute unresolved");
            p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
            assert!(p.owned);assert!(!matrix_is_volume(&p.tick(),false));
            p.event("nowPlaying",&json!({"state":3,"videoId":"ABCDEFGHIJK"}));
            assert!(!matrix_is_volume(&p.tick(),false),"incomplete Starting cannot restore");
            if preroll{
                matrix_ad(&mut p,false,"11234567890");
                assert!(!matrix_is_volume(&p.tick(),false),"active advertisement holds owned mute");
                p.event("onAdStateChange",&json!({"adState":0}));
            }
            p.event("nowPlaying",&json!({"state":3,"videoId":"ABCDEFGHIJK","currentTime":0,"duration":120}));
            assert_eq!(matrix_is_volume(&p.tick(),false),early,"only valid opt-in Starting restores");
            if !early{
                p.event("nowPlaying",&json!({"state":2,"videoId":"ABCDEFGHIJK","currentTime":1,"duration":120}));
                assert!(!matrix_is_volume(&p.tick(),false),"Aggressive Paused remains muted");
                p.event("nowPlaying",&json!({"state":1,"videoId":"ABCDEFGHIJK","currentTime":2,"duration":120}));
                assert!(matrix_is_volume(&p.tick(),false),"valid Playing restores");
            }
            p.event("onVolumeChanged",&json!({"volume":42,"muted":false}));assert!(!p.owned);
        }
    }
}
#[test]
fn aggressive_ended_characterization_respects_shared_premuted_and_manual_override(){
    for (count,muted) in [(2,false),(1,true)]{
        let mut p=matrix_player("cooperative","aggressive",count,muted);
        matrix_main(&mut p,1);
        p.event("nowPlaying",&json!({"state":0,"videoId":"abcdefghijk","currentTime":120,"duration":120}));
        assert!(!matrix_is_volume(&p.tick(),true));assert!(!p.owned);
        matrix_main(&mut p,1);assert!(!matrix_is_volume(&p.tick(),false));
    }
    let mut p=matrix_player("cooperative","aggressive",1,false);
    matrix_main(&mut p,1);p.event("nowPlaying",&json!({"state":0,"videoId":"abcdefghijk","currentTime":120,"duration":120}));
    assert!(matrix_is_volume(&p.tick(),true));p.event("onVolumeChanged",&json!({"volume":42,"muted":true}));
    p.event("onVolumeChanged",&json!({"volume":39,"muted":true}));assert!(!p.owned);
    matrix_main(&mut p,1);assert!(!matrix_is_volume(&p.tick(),false),"manual volume ownership revocation remains");
}
