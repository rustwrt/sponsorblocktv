use super::*;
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
            let queue = d["videoIds"].as_str()
                .map(|v| v.split(',').collect::<Vec<_>>())
                .or_else(|| d["videoIds"].as_array()
                    .map(|v| v.iter().map(text).collect()));
            d["videoId"].as_str().is_some_and(|v| v.is_empty() || video(v))
                || position("duration") || position("seekableStartTime") || position("seekableEndTime")
                || flag(&d["hasNext"]).is_some() || flag(&d["hasPrevious"]).is_some()
                || queue.is_some_and(|v| v.len() <= 200 && v.iter().all(|id| video(id)))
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
            if op == "queue_remove" && (s["queue_complete"] != true || s["video_id"] == t) {
                return Err("queue".into());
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
fn segments(cfg: &Value, id: &str, cats: &str, minimum: f64) -> Result<Value> {
    let base = text(&cfg["sponsorblock_api_url"]).trim_end_matches('/');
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
        Err(e) if e.to_string() == "HTTP 404" => return Ok(json!([])),
        v => v?,
    };
    let mut list = vec![];
    if let Some(items) = data
        .as_array()
        .and_then(|a| a.iter().find(|x| x["videoID"] == id))
        .and_then(|x| x["segments"].as_array())
    {
        for seg in items.iter().take(1024) {
            if !cats.split(',').any(|c| seg["category"] == c)
                || (!seg["actionType"].is_null() && seg["actionType"] != "skip")
            {
                continue;
            }
            if let (Some(start), Some(end)) = (num(&seg["segment"][0]), num(&seg["segment"][1])) {
                if start >= 0. && end > start && end <= 604800. {
                    list.push((start, end, seg["UUID"].clone()));
                }
            }
        }
    }
    list.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<Value> = vec![];
    for (start, end, id) in list {
        if let Some(prev) = merged.last_mut() {
            let last = num(&prev["end"]).unwrap();
            if last >= start {
                prev["end"] = json!(end.max(last));
                prev["UUID"].as_array_mut().unwrap().push(id);
                continue;
            }
        }
        merged.push(json!({"start":start,"end":end,"UUID":[id]}));
    }
    merged.retain(|v| num(&v["end"]).unwrap() - num(&v["start"]).unwrap() >= minimum);
    Ok(Value::Array(merged))
}
struct Ad {
    id: String,
    attempts: u16,
    at: Instant,
    start: Instant,
    pos: f64,
    duration: f64,
    manual: bool,
}
pub struct Player {
    debug: rustwrt_cast_core::survey_diag::Handle,
    state: State,
    pub cfg: Value,
    pub last: Instant,
    screen_present: bool,
    roster_seen: bool,
    mute_sent: Option<Instant>,
    unmute_sent: Option<Instant>,
    ad_started: Option<Instant>,
    stats_visible: Option<bool>,
    stats_path: PathBuf,
    stats: Value,
    session: Value,
    ad: Option<Ad>,
    owned: bool,
    // Volume sample our mute was dispatched at; an unexpected change
    // while owned is external control, not ours to restore over.
    owned_volume: Option<i64>,
    // Manual/external audio intervention suppresses Auto Mute until the
    // next main-playing transition or an explicit mode change.
    audio_suppressed: bool,
    was_main: bool,
    mode_seen: &'static str,
    aggressive_attempts: u8,
    volume_at: Option<Instant>,
    playback_at: Option<Instant>,
    restore_until: Option<Instant>,
    mute_at: Option<Instant>,
    sample: Instant,
    pos: f64,
    offset: f64,
    pending_video: String,
    nav: Value,
    pending: Option<(Value, Value, Value, Instant)>,
    manual_deadline: Option<Instant>,
    seek: Option<(f64, f64, Instant)>,
    lookup: Option<mpsc::Receiver<(String, Value, Value)>>,
    lookup_key: String,
    retry: Instant,
}
impl Player {
    pub fn new(state: State, path: PathBuf, cfg: Value, offset: f64) -> Result<Self> {
        let stats = if path.exists() {
            read(&path)?
        } else {
            json!({"skips":0,"milliseconds":0,"ad_skips":0,"ad_milliseconds":0,"ad_mutes":0})
        };
        let now = Instant::now();
        Ok(Self {
            debug: Default::default(),
            state,
            cfg,
            last: now,
            screen_present: false,
            roster_seen: false,
            mute_sent: None,
            unmute_sent: None,
            ad_started: None,
            stats_visible: None,
            stats_path: path,
            stats,
            session: json!({}),
            ad: None,
            owned: false,
            owned_volume: None,
            audio_suppressed: false,
            was_main: false,
            mode_seen: "",
            aggressive_attempts: 0,
            volume_at: None,
            playback_at: None,
            restore_until: None,
            mute_at: None,
            sample: now,
            pos: 0.,
            offset,
            pending_video: String::new(),
            nav: json!({}),
            pending: None,
            manual_deadline: None,
            seek: None,
            lookup: None,
            lookup_key: String::new(),
            retry: now,
        })
    }
    pub fn playing(&self) -> bool {
        self.state.lock().unwrap()["playback"] == 1
    }
    pub fn connected(&self) -> bool {
        self.state.lock().unwrap()["connection"] == "connected"
    }
    pub fn debug_handle(&self) -> rustwrt_cast_core::survey_diag::Handle {
        self.debug.clone()
    }
    /// Debug capture may only start on a confirmed current receiver
    /// stream: valid receiver evidence, connected, screen in roster.
    pub fn debug_confirmed(&self, name: &str, v: &Value) -> bool {
        receiver_evidence(name, v) && self.connected() && !self.waiting_for_screen()
    }
    fn main_playing(&self, s: &Value) -> bool {
        self.ad.is_none() && s["playback"] == 1 && video(text(&s["video_id"]))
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
        if self.in_ad() {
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
    fn expire_restore(&mut self) {
        if self
            .restore_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.owned = false;
            self.owned_volume = None;
            self.mute_sent = None;
            self.unmute_sent = None;
            self.restore_until = None;
        }
    }
    pub fn audio_urgent(&self) -> bool {
        if self.in_ad() {
            return true;
        }
        let s = self.state.lock().unwrap();
        if self.owned {
            return s["muted"] == true && matches!(s["playback"].as_i64(), Some(1 | 2));
        }
        // Aggressive mute of idle/paused/buffering is time-sensitive too.
        auto_mute_mode(&s["policy_overrides"]) == "aggressive"
            && !self.audio_suppressed
            && s["connection"] == "connected"
            && s["muted"] == false
            && !self.main_playing(&s)
            && matches!(s["playback"].as_i64(), Some(-1 | 0 | 2 | 3 | 4 | 5))
    }
    pub fn audio_waiting(&self) -> bool {
        self.mute_sent.is_some() || self.unmute_sent.is_some()
    }
    pub fn awaiting_volume(&self) -> bool {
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
    pub fn disconnect(&mut self, reason: &str) {
        let mut s = self.state.lock().unwrap();
        s["connection"] = json!("disconnected");
        s["connection_reason"] = json!(reason);
    }
    /// Dedicated retry bookkeeping, never a connection state:
    /// consecutive attempts since the last proven connection and the
    /// scheduled delay before the next attempt.
    pub fn set_retry(&mut self, count: u32, wait_ms: u64, reason: &str) {
        let mut s = self.state.lock().unwrap();
        s["connection"] = json!("disconnected");
        s["connection_reason"] = json!(reason);
        s["retry_count"] = json!(count);
        s["retry_in_ms"] = json!(wait_ms);
    }
    /// Session replacement always starts unproven: disconnected until
    /// validated receiver evidence in the new session says otherwise.
    /// The last reason and retry counter survive the attempt so the UI
    /// can explain the disconnect; `retry_in_ms` 0 means an attempt
    /// is due now. Auto Mute ownership handling is unchanged.
    pub fn reset(&mut self) {
        // Reader/session replacement clears any debug capture.
        if let Ok(mut c) = self.debug.lock() {
            c.invalidate();
        }
        self.audio_suppressed = false;
        self.was_main = false;
        self.aggressive_attempts = 0;
        self.volume_at = None;
        self.playback_at = None;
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
        self.pending = None;
        self.ad = None;
        self.seek = None;
        self.manual_deadline = None;
        self.pending_video.clear();
        self.nav = json!({});
        self.lookup_key.clear();
        self.mute_at = None;
        if !self.owned {
            self.mute_sent = None;
            self.unmute_sent = None;
        }
        let mut s = self.state.lock().unwrap();
        if s["command_pending"] == true {
            s["command_status"] = json!("failed")
        }
        if !matches!(s["connection_reason"].as_str(), Some("offline" | "auth_error" | "network_error")) {
            s["connection_reason"] = Value::Null;
        }
        if s["retry_count"].as_u64().is_none() {
            s["retry_count"] = json!(0);
        }
        s["retry_in_ms"] = json!(0);
        for (k,v) in json!({"duration":0,"position":0,"ad_duration":0,"ad_position":0,"ad_skip_at":null,"ad_skip_in":null,"ad_skip_estimated":false,"ad_skippable":null,"up_next":"","autoplay":null,"quality":null,"muted":false,"connection":"disconnected","ad_active":false,"ad_can_skip":false,"ad_skip_pending":false,"command_pending":false,"position_known":false,"video_id":"","title":"","author":"","has_next":false,"has_previous":false,"queue_complete":false,"queue":null,"playback":-2,"volume":-1,"mute_known":false,"segments":[],"speed":1,"auto_seek_pending":false,"controllers":[],"controller_count":null}).as_object().unwrap(){s[k]=v.clone();}
    }
    fn record(&mut self, s: &mut Value, kind: &str, seconds: f64) {
        if s["policy_overrides"]["statistics"] != "1" {
            return;
        }
        for totals in [&mut self.stats, &mut self.session] {
            totals[kind] = json!(totals[kind].as_u64().unwrap_or(0) + 1);
            let field = if kind == "skips" {
                "milliseconds"
            } else {
                "ad_milliseconds"
            };
            totals[field] =
                json!(totals[field].as_u64().unwrap_or(0) + (seconds.max(0.) * 1000.) as u64);
        }
        self.stats_visible = None;
        if save(&self.stats_path, &self.stats).is_err() {
            eprintln!("Unable to save statistics")
        }
    }
    fn finish_ad(&mut self, s: &mut Value, skipped: bool) {
        if let Some(a) = self.ad.take() {
            if skipped && a.attempts > 0 {
                self.record(
                    s,
                    "ad_skips",
                    a.duration - a.pos - a.start.elapsed().as_secs_f64(),
                )
            }
        }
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
        s["playback"] = json!(0);
    }
    pub fn event(&mut self, name: &str, d: &Value) {
        if !valid_receiver_event(name, d) {
            return;
        }
        self.apply_event(name, d);
        self.confirm(name, d);
    }
    fn apply_event(&mut self, name: &str, d: &Value) {
        let state = self.state.clone();
        let mut s = state.lock().unwrap();
        let id = text(&d["videoId"]);
        let code = num(&d["state"]).unwrap_or(-99.) as i32;
        if receiver_evidence(name, d) {
            self.last = Instant::now();
            s["connection"] = json!("connected");
            s["connection_reason"] = Value::Null;
            s["retry_count"] = json!(0);
            s["retry_in_ms"] = Value::Null;
            if name == "onVolumeChanged" {
                self.volume_at = Some(Instant::now());
            } else {
                self.playback_at = Some(Instant::now());
            }
        }
        let ad_code = num(&d["adState"]).unwrap_or(code as f64) as i32;
        if name == "onAdStateChange" && matches!(ad_code, 0 | 1082) || code == 1082 {
            self.finish_ad(&mut s, ad_code == 1082 || code == 1082);
            return;
        }
        let embedded = matches!(name, "nowPlaying" | "onStateChange")
            && (ad_code == 1081
                || (ad_code == 1
                    && !text(&d["adVideoId"]).is_empty()
                    && num(&d["adCurrentTime"]).is_some()));
        if matches!(name, "adPlaying" | "onAdStateChange") || code == 1081 || embedded {
            if name == "onAdStateChange"
                && self.ad.is_none()
                && ad_code == -99
                && flag(&d["isSkipEnabled"]) != Some(true)
            {
                return;
            }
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
                s["ad_dispatch_ms"] = Value::Null;
                s["ad_mute_attempts"] = json!(0);
                s["ad_restore_ms"] = Value::Null;
                self.ad = Some(Ad {
                    id: aid.into(),
                    attempts: 0,
                    at: Instant::now(),
                    start: Instant::now(),
                    pos: 0.,
                    duration: 0.,
                    manual: false,
                });
                s["ad_can_skip"] = json!(false);
                s["ad_skip_pending"] = json!(false);
                s["ad_skippable"] = Value::Null;
            }
            let a = self.ad.as_mut().unwrap();
            if !aid.is_empty() {
                a.id = aid.into()
            }
            if let Some(v) = num(&d["adCurrentTime"]).or_else(|| {
                if code != 1081 && !embedded {
                    num(&d["currentTime"])
                } else {
                    None
                }
            }) {
                a.pos = v;
                a.start = Instant::now();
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
            s["playback"] = json!(1081);
            s["position_known"] = json!(false);
            self.seek = None;
            return;
        }
        match name {
            "nowPlaying" | "onStateChange" => {
                if let Some(a) = &self.ad {
                    if a.start.elapsed().as_secs() < 6 || !video(id) || id == a.id || code != 1 {
                        return;
                    }
                    self.finish_ad(&mut s, false)
                }
                if d["videoId"].is_string() && s["video_id"] != id {
                    s["video_id"] = json!(id);
                    s["title"] = json!("");
                    s["author"] = json!("");
                    s["segments"] = json!([]);
                    s["position_known"] = json!(false);
                    s["duration"] = json!(0);
                    s["seek_end"] = json!(0);
                    s["seek_start"] = json!(0);
                    self.pos = 0.;
                    self.seek = None;
                    for (k, key) in [("has_next", "hasNext"), ("has_previous", "hasPrevious")] {
                        s[k] =
                            json!(self.pending_video == id && flag(&self.nav[key]) == Some(true));
                    }
                    self.pending_video.clear();
                    self.nav = json!({});
                    self.lookup_key.clear();
                }
                if let Some(pos) = num(&d["currentTime"]) {
                    if let Some((from, to, at)) = self.seek {
                        if pos >= to - 0.5
                            && pos <= to + 3.
                            && from + at.elapsed().as_secs_f64() < to - 0.5
                        {
                            self.record(&mut s, "skips", to - from);
                            self.seek = None;
                        }
                    }
                    self.pos = pos;
                    self.sample = Instant::now();
                    s["position_known"] = json!(true);
                }
                if code != -99 {
                    s["playback"] = json!(code)
                }
                if let Some(n) = num(&d["duration"]) {
                    s["duration"] = json!(n);
                    s["seek_end"] = json!(n)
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
                if let Some(vol) = num(&d["volume"]).filter(|v| (0. ..=100.).contains(v)) {
                    s["volume"] = json!(vol as i64)
                }
                if let Some(m) = flag(&d["muted"]) {
                    if let Some(t) = self.unmute_sent.filter(|_| !m) {
                        self.unmute_sent = None;
                        s["ad_restore_ms"] = json!(t.elapsed().as_millis() as u64);
                        self.mute_at = None;
                    }
                    if m && self.owned && self.mute_sent.take().is_some() {
                        if !self.in_ad() {
                            self.mute_at = None;
                        }
                        if let Some(t) = self.ad_started {
                            s["ad_mute_ms"] = json!(t.elapsed().as_millis() as u64);
                        }
                        // Only ad-caused mutes count as ad_mutes;
                        // aggressive idle/paused mutes do not.
                        if self.in_ad() {
                            self.record(&mut s, "ad_mutes", 0.)
                        }
                    }
                    // Aggressive ownership is sample-exact: a volume
                    // change we did not dispatch while we own the mute
                    // is external control; relinquish and suppress
                    // instead of restoring over the user's change.
                    if m
                        && self.owned
                        && auto_mute_mode(&s["policy_overrides"]) == "aggressive"
                        && self.owned_volume.is_some()
                        && num(&s["volume"]).map(|v| v as i64) != self.owned_volume
                    {
                        self.owned = false;
                        self.owned_volume = None;
                        self.mute_sent = None;
                        self.restore_until = None;
                        self.audio_suppressed = true;
                    }
                    if !m {
                        if self.owned && self.in_ad() && s["muted"] == true {
                            if let Some(a) = &mut self.ad {
                                a.manual = true
                            }
                        }
                        // A delayed pre-mute sample can arrive before the TV acknowledges mute.
                        if s["muted"] == true
                            || self.mute_at.is_none_or(|t| t.elapsed().as_secs() >= 2)
                        {
                            if self.owned && s["muted"] == true {
                                // External unmute of our mute: respect
                                // it until main playback resumes.
                                self.audio_suppressed = true;
                            }
                            self.owned = false;
                            self.owned_volume = None;
                            self.mute_sent = None;
                            self.restore_until = None;
                        }
                    }
                    s["muted"] = json!(m);
                    s["mute_known"] = json!(true);
                }
            }
            "onPlaybackSpeedChanged" => s["speed"] = json!(num(&d["playbackSpeed"]).unwrap_or(1.)),
            "onVideoQualityChanged" => s["quality"] = d["qualityLevel"].clone(),
            "autoplayUpNext" => s["up_next"] = json!(id),
            "onAutoplayModeChanged" => s["autoplay"] = d["autoplayMode"].clone(),
            "loungeStatus" => {
                let roster = serde_json::from_str::<Value>(text(&d["devices"]))
                    .unwrap_or_else(|_| d["devices"].clone());
                let Some(roster) = roster.as_array() else { return; };
                let present = roster.iter().any(|x| x["type"] == "LOUNGE_SCREEN");
                // A malformed/unknown roster is not proof that a
                // previously present screen left. Accept an empty full
                // roster, but never infer absence from unrecognized rows.
                if roster.iter().any(|x| x["type"].as_str().is_none_or(str::is_empty))
                    || (!present && roster.iter().any(|x| x["type"] != "REMOTE_CONTROL"))
                {
                    return;
                }
                self.roster_seen = true;
                self.screen_present = present;
                let controllers = roster
                    .iter()
                    .filter(|x| x["type"] == "REMOTE_CONTROL")
                    .map(|x| json!({"name":x["name"]}))
                    .collect::<Vec<_>>();
                s["controller_count"] = json!(controllers.len());
                s["controllers"] = json!(controllers);
            }
            "playlistModified" | "onPlaylistModified" | "nowPlayingPlaylist" => {
                self.pending_video = id.into();
                self.nav = d.clone();
                s["queue_complete"] = json!(false);
                s["queue"] = Value::Null;
            }
            _ => {}
        }
        if matches!(name, "hasPreviousNextChanged" | "onHasPreviousNextChanged")
            && video(id)
            && s["video_id"] != id
        {
            self.pending_video = id.into();
            self.nav = d.clone();
        }
        if let Some(list) = d["videoIds"]
            .as_str()
            .map(|q| q.split(',').collect::<Vec<_>>())
            .or_else(|| {
                d["videoIds"]
                    .as_array()
                    .map(|q| q.iter().map(text).collect())
            })
        {
            if list.len() <= 200 && list.iter().all(|v| video(v)) {
                s["queue"] = json!(list);
                s["queue_complete"] = json!(true);
                let current = text(&s["video_id"]);
                if list.iter().filter(|x| **x == current).count() == 1 {
                    let pos = list.iter().position(|x| *x == current).unwrap();
                    s["has_next"] = json!(pos + 1 < list.len());
                    s["has_previous"] = json!(pos > 0);
                }
            }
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
    }
    pub fn manual(&mut self, r: Value) -> Option<(String, Value)> {
        let mut s = self.state.lock().unwrap();
        // A stale queued request from an earlier connection must not execute
        // as (or clear the pending flag of) a newly accepted device command.
        if (r.get("_command_ticket").is_some() || s.get("_command_ticket").is_some())
            && r["_command_ticket"] != s["_command_ticket"] { return None; }
        if s["command_pending"] == true
            && s["connection"] == "connected"
            && s["policy_overrides"]["controller_mode"] != "passive"
        {
            if let Ok(cmd) = command(&s, &r) {
                if matches!(r["action"].as_str(), Some("mute" | "volume")) {
                    self.owned = false;
                    self.owned_volume = None;
                    self.mute_sent = None;
                    self.unmute_sent = None;
                    self.restore_until = None;
                    self.audio_suppressed = true;
                    if let Some(a) = &mut self.ad {
                        a.manual = true
                    }
                }
                if r["action"] == "skip_ad" {
                    if let Some(a) = &mut self.ad {
                        a.attempts = a.attempts.saturating_add(1);
                        a.at = Instant::now();
                        s["ad_skip_pending"] = json!(true)
                    }
                }
                if cmd.0 == "seekTo" {
                    self.seek = None
                }
                self.pending = Some((r, cmd.1.clone(), s["video_id"].clone(), Instant::now()));
                return Some(cmd);
            }
        }
        s["command_pending"] = json!(false);
        s["command_status"] = json!("failed");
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
        self.pending = None;
        let mut s = self.state.lock().unwrap();
        s["command_pending"] = json!(false);
        s["command_status"] = json!(if ok { "delivered" } else { "failed" });
    }
    fn confirm(&mut self, name: &str, d: &Value) {
        let Some((r, args, before, at)) = &self.pending else {
            return;
        };
        let mut s = self.state.lock().unwrap();
        let t = text(&r["text"]);
        let playback = matches!(name, "nowPlaying" | "onStateChange") && self.ad.is_none();
        let q = s["queue"]
            .as_array()
            .map(|v| v.as_slice())
            .unwrap_or_default();
        let confirmed = match text(&r["action"]) {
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
            "seek" | "back10" | "forward10" | "skip_segment" => {
                playback
                    && s["video_id"] == *before
                    && num(&d["currentTime"]).is_some_and(|v| {
                        (v - num(&args["newTime"]).unwrap_or(-100.)).abs()
                            <= 1.5 + at.elapsed().as_secs_f64()
                    })
            }
            "queue_add" | "queue_next" | "queue_remove" | "queue_move"
                if !d["videoIds"].is_null() && s["queue_complete"] == true =>
            {
                match text(&r["action"]) {
                    "queue_remove" => !q.iter().any(|v| v == t),
                    "queue_add" => q.last().is_some_and(|v| v == t),
                    "queue_next" => q.windows(2).any(|w| w[0] == *before && w[1] == t),
                    _ => args["videoIds"] == q.iter().map(text).collect::<Vec<_>>().join(","),
                }
            }
            _ => false,
        };
        if confirmed || at.elapsed().as_secs() >= 7 {
            s["command_status"] = json!(if confirmed { "sent" } else { "unconfirmed" });
            s["command_pending"] = json!(false);
            self.pending = None;
        }
    }
    #[cfg(test)]
    pub fn tick(&mut self) -> Option<(String, Value)> {
        self.select_action(false)
    }
    fn ad_snapshot(s: &mut Value, a: &Ad) {
        let raw = a.pos + a.start.elapsed().as_secs_f64();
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
    pub fn select_action(&mut self, urgent_only: bool) -> Option<(String, Value)> {
        self.expire_restore();
        if self.pending.is_some() {
            self.confirm("", &Value::Null)
        }

        let state = self.state.clone();
        let mut s = state.lock().unwrap();
        let visible = s["policy_overrides"]["statistics"] == "1";
        if self.stats_visible != Some(visible) {
            self.stats_visible = Some(visible);
            for (key, v) in [
                ("segment_stats", &self.session),
                ("lifetime_stats", &self.stats),
            ] {
                if s["policy_overrides"]["statistics"] != "1" {
                    s[key] = Value::Null;
                    continue;
                }
                let mut out = json!({});
                for k in ["skips", "ad_skips", "ad_mutes"] {
                    out[k] = json!(v[k].as_u64().unwrap_or(0))
                }
                let secs = num(&v["milliseconds"]).unwrap_or(0.) / 1000.;
                let ads = num(&v["ad_milliseconds"]).unwrap_or(0.) / 1000.;
                out["seconds"] = json!(secs);
                out["ad_seconds"] = json!(ads);
                out["total_seconds"] = json!(secs + ads);
                s[key] = out;
            }
        }
        if s["connection"] != "connected" {
            return None;
        }
        let p = &s["policy_overrides"];
        let skip_ads = p["skip_ads"] == "1";
        let mode = auto_mute_mode(p);
        if self.mode_seen != mode {
            // An explicit mode change ends manual suppression; an
            // in-flight owned mute is never transferred silently.
            if !self.mode_seen.is_empty() {
                self.audio_suppressed = false;
                self.aggressive_attempts = 0;
            }
            self.mode_seen = mode;
        }
        let main = self.main_playing(&s);
        if main && !self.was_main {
            self.audio_suppressed = false;
            self.aggressive_attempts = 0;
        }
        self.was_main = main;
        let p_audio = p["controller_mode"] != "passive";
        let enabled = p_audio && s["command_pending"] != true;
        let shared =
            p["controller_mode"] == "cooperative" && num(&s["controller_count"]).unwrap_or(0.) > 1.;
        let fresh = self.sample.elapsed().as_secs() < 15;
        if !fresh {
            s["position_known"] = json!(false)
        }
        let pos = self.pos
            + if s["playback"] == 1 && fresh {
                self.sample.elapsed().as_secs_f64() * num(&s["speed"]).unwrap_or(1.)
            } else {
                0.
            };
        if s["position_known"] == true {
            s["position"] = json!(pos)
        }
        if self
            .seek
            .is_some_and(|(_, _, t)| t.elapsed().as_secs() >= 5)
        {
            self.seek = None
        }
        s["auto_seek_pending"] = json!(self.seek.is_some());
        // A navigation acknowledgement may arrive after a short pre-roll.
        // Never compete with manual volume or mute actions.
        let audio_allowed = p_audio
            && (s["command_pending"] != true
                || matches!(
                    text(&s["command_action"]),
                    "previous" | "next" | "play_video"
                ));
        let can_mute = audio_allowed
            && !shared
            && s["mute_known"] == true
            && num(&s["volume"]).is_some_and(|v| (0. ..=100.).contains(&v))
            && self
                .mute_at
                .is_none_or(|t| t.elapsed().as_millis() >= if self.in_ad() { 850 } else { 750 });
        // Aggressive is stricter than Normal: confirmed roster with the
        // screen present, exactly one controller, no navigation in
        // flight, and fresh playback + audio evidence. Anonymous
        // onVolumeChanged matching our dispatch is inferred ownership,
        // never authenticated attribution.
        let aggressive_ok = mode == "aggressive"
            && self.roster_seen
            && self.screen_present
            && num(&s["controller_count"]) == Some(1.)
            && self.pending_video.is_empty()
            && self.pending.is_none()
            && self.playback_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15))
            && self.volume_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        if let Some(a) = &mut self.ad {
            Self::ad_snapshot(&mut s, a);
            let ready = a.attempts == 0 || a.at.elapsed().as_millis() >= 1500;
            if ready {
                s["ad_skip_pending"] = json!(false)
            }
            if audio_allowed && skip_ads && s["ad_can_skip"] == true && ready && a.attempts < 3 {
                a.attempts += 1;
                a.at = Instant::now();
                s["ad_skip_pending"] = json!(true);
                return Some(("skipAd".into(), json!({})));
            }
            if can_mute
                && mode != "off"
                && (mode == "normal" || aggressive_ok)
                && !self.audio_suppressed
                && !a.manual
                && s["muted"] == false
                && s["ad_mute_attempts"].as_u64().unwrap_or(0) < 3
            {
                self.owned = true;
                self.owned_volume = num(&s["volume"]).map(|v| v as i64);
                if s["ad_dispatch_ms"].is_null() {
                    s["ad_dispatch_ms"] =
                        json!(self.ad_started.map(|t| t.elapsed().as_millis() as u64));
                }
                s["ad_mute_attempts"] = json!(s["ad_mute_attempts"].as_u64().unwrap_or(0) + 1);
                self.mute_sent = Some(Instant::now());
                self.unmute_sent = None;
                self.restore_until = None;
                self.mute_at = Some(Instant::now());
                return Some((
                    "setVolume".into(),
                    json!({"volume":s["volume"],"muted":true}),
                ));
            }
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
            && !main
            && matches!(s["playback"].as_i64(), Some(-1 | 0 | 2 | 3 | 4 | 5))
            && self.aggressive_attempts < 3
        {
            self.aggressive_attempts += 1;
            self.owned = true;
            self.owned_volume = num(&s["volume"]).map(|v| v as i64);
            self.mute_sent = Some(Instant::now());
            self.unmute_sent = None;
            self.restore_until = None;
            self.mute_at = Some(Instant::now());
            return Some((
                "setVolume".into(),
                json!({"volume":s["volume"],"muted":true}),
            ));
        }
        // Restore only audio we own: Aggressive waits for confirmed
        // main Playing; Normal keeps legacy playing/paused restore;
        // Off hands audio back immediately outside an ad.
        let restore = match mode {
            "aggressive" => main,
            "off" => true,
            _ => matches!(s["playback"].as_i64(), Some(1 | 2)),
        };
        if can_mute && self.owned && s["muted"] == true && restore {
            self.mute_at = Some(Instant::now());
            self.unmute_sent.get_or_insert_with(Instant::now);
            self.mute_sent = None;
            return Some((
                "setVolume".into(),
                json!({"volume":s["volume"],"muted":false}),
            ));
        }
        let p = &s["policy_overrides"];
        if urgent_only {
            return None;
        }
        let autoplay = p["auto_play"] == "1";
        let fetch = p["skip_sponsorblock"] == "1";
        let id = text(&s["video_id"]);
        if !video(id) {
            return None;
        }
        let cats = text(&p["skip_categories"]);
        let minimum = num(&p["minimum_skip_length"]).unwrap_or(1.);
        let key = format!("{id}:{cats}:{minimum}:{}", p["skip_sponsorblock"]);
        if self.lookup_key != key && self.lookup.is_none() && Instant::now() >= self.retry {
            let id = id.to_owned();
            let cats = cats.to_owned();
            s["segments"] = json!([]);

            let (tx, rx) = mpsc::channel();
            self.lookup = Some(rx);
            self.lookup_key = key.clone();
            let cfg = self.cfg.clone();
            let fetch = fetch && cats != "none";
            let key = key.clone();
            let _=thread::Builder::new().name("metadata".into()).spawn(move||{
 let mut data=if fetch{segments(&cfg,&id,&cats,minimum).unwrap_or_default()}else{json!([])};
 if let Some(list)=cfg["channel_whitelist"].as_array().filter(|v|!v.is_empty()){
 let chan=channel(&id);
 if chan.is_empty()||list.iter().any(|c|c["id"]==chan){data=json!([])}
 }
 let meta=net::json(&format!("https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}&format=json"),None).unwrap_or_default();
 let _=tx.send((key,data,meta));
 });
        }
        if let Some(rx) = &self.lookup {
            match rx.try_recv() {
                Ok((k, list, meta)) => {
                    self.lookup = None;
                    if k == key {
                        s["title"] = meta["title"].clone();
                        s["author"] = meta["author_name"].clone();
                        if list.is_array() {
                            s["segments"] = list;
                            self.lookup_key = k
                        } else {
                            self.lookup_key.clear();
                            self.retry = Instant::now() + Duration::from_secs(30)
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.lookup = None;
                    self.lookup_key.clear();
                    self.retry = Instant::now() + Duration::from_secs(30)
                }
                _ => {}
            }
        }
        if self.lookup_key != key {
            s["segments"] = json!([]);
            return None;
        }
        if enabled
            && fetch
            && self.seek.is_none()
            && fresh
            && s["position_known"] == true
            && s["playback"] == 1
        {
            for item in s["segments"].as_array().into_iter().flatten() {
                let end = num(&item["end"])?;
                if pos + self.offset >= num(&item["start"])?
                    && pos < end - 0.3
                    && end <= num(&s["duration"]).unwrap_or(0.) + 0.5
                {
                    self.seek = Some((pos, end, Instant::now()));
                    s["auto_seek_pending"] = json!(true);
                    return Some(("seekTo".into(), json!({"newTime":end})));
                }
            }
        }
        if enabled
            && !shared
            && s["autoplay"].is_string()
            && self.manual_deadline.is_none_or(|t| Instant::now() >= t)
        {
            let mode = if autoplay { "ENABLED" } else { "DISABLED" };
            if s["autoplay"] != mode {
                self.manual_deadline = Some(Instant::now() + Duration::from_secs(60));
                return Some(("setAutoplayMode".into(), json!({"autoplayMode":mode})));
            }
        }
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
        p.mute_at = Some(Instant::now() - Duration::from_millis(900));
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
            p.mute_at = Some(Instant::now() - Duration::from_secs(1));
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
        assert!(p.seek.is_none())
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
    state.lock().unwrap()["policy_overrides"]["statistics"] = json!("0");
    p.tick();
    assert!(state.lock().unwrap()["segment_stats"].is_null());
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
    p.mute_at = None;
    assert_eq!(p.tick().unwrap().1["muted"], true);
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
