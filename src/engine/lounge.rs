use super::*;
use net::{bytes, form, Frames};
use player::Player;
use std::sync::atomic::{AtomicBool, Ordering};
const BASE: &str = "https://www.youtube.com/api/lounge";
// The application identifier describes our own Core build. Build revision
// is the versioned release revision, never the manifest sequence.
fn app_for(version:&str,revision:Option<u32>)->String{
    match revision{
        Some(r)=>format!("khaiphan-sponsorblocktv-linux-{version}-r{r}"),
        None=>format!("khaiphan-sponsorblocktv-linux-{version}-dev"),
    }
}
fn app()->&'static str{
    static APP:std::sync::OnceLock<String>=std::sync::OnceLock::new();
    APP.get_or_init(||app_for(rustwrt_cast_core::identity::CORE_VERSION,
        option_env!("SBTV_BUILD_REVISION").and_then(|r|r.parse::<u32>().ok()))).as_str()
}
// Never print arbitrary receiver-supplied payloads, tokens or Screen IDs.
fn disconnect_category(reason: Option<&str>) -> &'static str {
    match reason {
        Some("compromisedReceiver") => "offline:compromisedReceiver",
        _ => "offline:screenDisconnected",
    }
}
struct Session {
    debug_reader: Option<rustwrt_cast_core::survey_diag::ReaderEpoch>,
    sid: String,
    gsession: String,
    aid: i64,
    rid: u64,
    offset: u64,
    token: String,
    screen: String,
    controller_id: String,
    name: String,
}
impl Session {
    fn url(&self, rid: &str) -> String {
        let query = form(&[
            ("name", &self.name),
            ("loungeIdToken", &self.token),
            ("SID", &self.sid),
            ("AID", &self.aid.to_string()),
            ("gsessionid", &self.gsession),
            ("device", "REMOTE_CONTROL"),
            ("app", app()),
            ("VER", "8"),
            ("v", "2"),
            ("RID", rid),
        ]);
        format!("{BASE}/bc/bind?{query}")
    }
    fn prepare(&mut self, cmd: &str, args: &Value) -> Result<(String, String)> {
        let verify = cmd == "setVolume" && args["muted"].is_boolean();
        let mut body = form(&[
            ("count", if verify { "2" } else { "1" }),
            ("ofs", &self.offset.to_string()),
            ("req0__sc", cmd),
        ]);
        for (k, v) in args.as_object().ok_or("parameters")? {
            let value = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            body.push_str(&format!("&req0_{}={}", net::encode(k), net::encode(&value)));
        }
        if verify {
            body.push_str("&req1__sc=getVolume");
        }
        self.offset += if verify { 2 } else { 1 };
        self.rid += 1;
        Ok((self.url(&self.rid.to_string()), body))
    }
    fn apply(&mut self, e: Value, p: &mut Player) -> Result<()> {
        let n = e[0]
            .as_i64()
            .or_else(|| e[0].as_str()?.parse().ok())
            .ok_or("event sequence")?;
        if n <= self.aid {
            return Ok(());
        }
        self.aid = n;
        match e[1][0].as_str().ok_or("event name")? {
            "c" => {self.sid=e[1][1].as_str().ok_or("sid")?.into();p.debug_phase("handshake_received",None,None,None);}
            "S" => {self.gsession=e[1][1].as_str().ok_or("session")?.into();p.debug_phase("session_received",None,None,None);}
            "loungeScreenDisconnected" => {
                drop(self.debug_reader.take());
                // TV off / receiver gone: disconnected at once, not
                // only when the outer retry loop gets around to it.
                p.disconnect("offline");
                return Err(disconnect_category(e[1][1]["reason"].as_str()).into());
            }
            "stop" => {
                drop(self.debug_reader.take());
                p.disconnect("offline");
                return Err("offline:stop".into());
            }
            name => {
                let screen_was_here = p.screen_here();
                if let Some(d) = &self.debug_reader {
                    d.observe(name, &e[1][1]);
                }
                // Metadata must not confirm a connection. Publish only the
                // bounded receiver name after independent receiver evidence.
                if name == "loungeStatus" && !self.sid.is_empty() && !self.gsession.is_empty() {
                    p.observe_receiver_name(&e[1][1], &self.screen,
                        &[&self.token, &self.sid, &self.gsession, &self.controller_id]);
                }
                p.event_from_session(name,&e[1][1],Some(&self.controller_id));
                p.debug_snapshot();
                // A full, newly sequenced roster removing the
                // previously confirmed screen is stronger evidence
                // than silence. Reconnect and recheck availability
                // rather than claiming physical power is off on a
                // transient roster change. Idle (valid state, no
                // video) is connected, not disconnected.
                if name == "loungeStatus" && screen_was_here && !p.screen_here() {
                    drop(self.debug_reader.take());
                    p.disconnect("offline");
                    return Err("screen_missing".into());
                }
                if p.debug_confirmed(name, &e[1][1]) {
                    if let Some(d) = &self.debug_reader {
                        d.confirm();
                    }
                }
            }
        }
        Ok(())
    }
}
pub fn auth(screen: &str) -> Result<String> {
    Ok(auth_with_name_fields(screen)?.0)
}
// Presence diagnostics piggyback on the already-required lookup.
// They are never used to choose a receiver name or authorize anything.
fn auth_with_name_fields(screen: &str) -> Result<(String,Value)> {
    let v = net::json(
        &format!("{BASE}/pairing/get_lounge_token_batch"),
        Some(&form(&[("screen_ids", screen)])),
    )?;
    let token = v["screens"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["screenId"] == screen))
        .and_then(|s| s["loungeToken"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or("auth")?;
    Ok((token.into(), lookup_name_fields(&v, screen, token, true)))
}
fn availability_response(token: &str) -> Result<Value> {
    net::json(
        &format!("{BASE}/pairing/get_screen_availability"),
        Some(&form(&[("lounge_token", token)])),
    )
}
// Require one exact, unambiguous response row. Existing availability
// semantics intentionally permit missing identity and are unchanged;
// such a result must not provide name diagnostics.
fn lookup_name_fields(v: &Value, screen: &str, token: &str, auth: bool) -> Value {
    if screen.is_empty() || token.is_empty() { return Value::Null; }
    let Some(rows) = v["screens"].as_array() else { return Value::Null; };
    if rows.len() != 1 { return Value::Null; }
    let row = &rows[0];
    let same_screen = row["screenId"].as_str() == Some(screen);
    let same_token = row["loungeToken"].as_str() == Some(token);
    if ["screenId","screen_id"].iter().any(|k|
        row.get(*k).is_some_and(|v|v.as_str()!=Some(screen)))
        || row.get("loungeToken").is_some_and(|v|v.as_str()!=Some(token))
        || (auth && !(same_screen && same_token))
        || (!auth && !(same_screen || same_token))
    { return Value::Null; }
    // Discard all actual text; only per-field enums survive this call.
    player::receiver_name_fields(row,screen,&[token]).2
}
fn available(v: &Value, screen: &str, token: &str) -> bool {
    v["screens"].as_array().is_some_and(|a| {
        a.iter().any(|s| {
            s["status"] == "online"
                && (s["screenId"].is_null() || s["screenId"] == screen)
                && (s["loungeToken"].is_null() || s["loungeToken"] == token)
        })
    })
}
pub fn online(screen: &str, token: &str) -> Result<bool> {
    Ok(available(&availability_response(token)?, screen, token))
}
/// A false legacy availability result is NOT offline proof: missing,
/// malformed, wrong-target and unknown-status responses also return
/// false. Trial demands one explicit offline response tied to the exact
/// requested receiver (at least one identity field, no conflicting field).
#[cfg(any(test, feature = "handoff-runtime"))]
fn trial_explicit_offline(v: &Value, screen: &str, token: &str) -> bool {
    if screen.is_empty() || token.is_empty() { return false; }
    let Some(rows) = v["screens"].as_array() else { return false; };
    if rows.len() != 1 { return false; }
    let row=&rows[0];
    let screen_matches=row["screenId"].as_str()==Some(screen);
    let token_matches=row["loungeToken"].as_str()==Some(token);
    row["status"]=="offline" && (screen_matches || token_matches)
        && (row["screenId"].is_null() || screen_matches)
        && (row["loungeToken"].is_null() || token_matches)
}
fn registration_form(name:&str,controller:&str,token:&str)->String{
    let params = json!({"setStatesParams":json!({"playbackSpeed":0}).to_string()}).to_string();
    form(&[
        ("id", controller),
        ("mdx-version", "3"),
        ("TYPE", "xmlhttp"),
        ("theme", "cl"),
        ("sessionSource", "MDX_SESSION_SOURCE_UNKNOWN"),
        ("connectParams", &params),
        ("RID", "1"),
        ("CVER", "1"),
        ("capabilities", "que,dsdtr,atp,vsp"),
        ("ui", "false"),
        ("app", app()),
        ("pairing_type", "manual"),
        ("VER", "8"),
        ("loungeIdToken", token),
        ("device", "REMOTE_CONTROL"),
        ("name", name),
    ])
}
fn bind(p: &mut Player, screen: &str, controller: &str, token: &str) -> Result<Session> {
    let name = p.cfg["join_name"]
        .as_str()
        .unwrap_or("SponsorBlockTV")
        .to_owned();
    let data=registration_form(&name,controller,token);
    let raw = bytes(
        &format!("{BASE}/bc/bind?RID=1&VER=8&CVER=1&auth_failure_option=send_error"),
        Some(&data),
    )?;
    let mut s = Session {
        debug_reader: rustwrt_cast_core::survey_diag::ReaderEpoch::begin(p.debug_handle()),
        sid: String::new(),
        gsession: String::new(),
        aid: -1,
        rid: 1,
        offset: 1,
        token: token.into(),
        screen: screen.into(),
        controller_id: controller.into(),
        name,
    };
    let mut frames = Frames::default();
    frames.feed(&raw, |e| s.apply(e, p))?;
    if !frames.complete() || s.sid.is_empty() || s.gsession.is_empty() {
        return Err("bind".into());
    }
    Ok(s)
}
// No queued control commands. A slow status reply may overlap an urgent
// action only after the entire preceding request has been written.
#[derive(Clone, Copy)]
enum Kind {
    Manual,
    ManualUndo,
    Auto,
    AutoSeek,
    AutoVolume,
    Probe,
}
struct Post {
    url: String,
    body: String,
    kind: Kind,
    // Ownership follows the exact queued/writer job, even across session
    // cancellation. Never use a dropped receiver or reset as proof of
    // completed delivery. The ticket's Drop releases the private reservation.
    automatic_ticket: Option<player::AutomaticWriteTicket>,
    control_ticket:Option<super::control_writes::WriteTicket>,
}
fn writer(events: mpsc::SyncSender<Input>) -> Result<mpsc::SyncSender<Post>> {
    let (send, recv) = mpsc::sync_channel::<Post>(1);
    let warm = net::take_idle();
    thread::Builder::new()
        .name("lounge-post".into())
        .spawn(move || {
            net::accept_idle(warm);
            while let Ok(job) = recv.recv() {
                let result = net::request_observed(
                    &job.url,
                    Some(&job.body),
                    false,
                    |_| Ok(()),
                    || {
                        if matches!(job.kind, Kind::Probe) {
                            let _ = events.send(Input::ProbeWritten(Instant::now()));
                        }
                    },
                )
                .err()
                .map(|e| e.to_string());
                // Request is terminal before reporting Done; release even
                // if the session receiver has disappeared.
                drop(job.automatic_ticket);drop(job.control_ticket);
                if events.send(Input::Done(job.kind, result)).is_err() {
                    break;
                }
            }
        })?;
    Ok(send)
}
// The retained path is used by the coordinated worker.
#[cfg(any(test, feature = "handoff-runtime"))]
fn writer_trial(events: mpsc::SyncSender<Input>, tasks: &Arc<super::teardown_trial::TaskGroup>) -> Result<mpsc::SyncSender<Post>> {
    let (send,recv)=mpsc::sync_channel::<Post>(1);
    let warm=net::take_idle();
    let child_group=tasks.clone();
    tasks.spawn("lounge-post-trial", move |cancel| {
        let _scope=net::trial_scope(child_group.clone(),Some(cancel.clone()));
        net::accept_idle(warm);
        while !cancel.stopped() {
            let job=match recv.recv_timeout(Duration::from_millis(20)) {
                Ok(v)=>v,
                Err(mpsc::RecvTimeoutError::Timeout)=>continue,
                Err(mpsc::RecvTimeoutError::Disconnected)=>break,
            };
            let Some(_permit)=cancel.admit() else { break; };
            child_group.note_write();
            // Already admitted writes may partially deliver. Cancellation
            // never resubmits or claims an unknown POST is safe.
            let result=net::request_observed(&job.url,Some(&job.body),false,|_|Ok(()),|| {
                if matches!(job.kind,Kind::Probe) {
                    let _=cancel.send(&events,Input::ProbeWritten(Instant::now()));
                }
            }).err().map(|e|e.to_string());
            drop(job.automatic_ticket);drop(job.control_ticket);
            if cancel.send(&events,Input::Done(job.kind,result)).is_err() { break; }
        }
    })?;
    Ok(send)
}
#[derive(Default)]
struct Gate {
    control: bool,
    probe: bool,
    written: Option<Instant>,
}
impl Gate {
    fn ready(&self, urgent: bool) -> bool {
        !self.control
            && (!self.probe
                || (urgent
                    && self
                        .written
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(120))))
    }
    fn finish(&mut self, kind: Kind) {
        if matches!(kind, Kind::Probe) {
            self.probe = false;
            self.written = None;
        } else {
            self.control = false;
        }
    }
}
enum Input {
    ProbeWritten(Instant),
    Done(Kind, Option<String>),
    Event(u64, Value),
    End(u64, String),
}
#[derive(Default)]
struct ReadControl {
    cancelled: AtomicBool,
    socket: Mutex<Option<std::net::TcpStream>>,
}
impl ReadControl {
    fn attach(&self, sock: &std::net::TcpStream) -> Result<()> {
        let mut guard = self.socket.lock().unwrap();
        if self.cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        *guard = Some(sock.try_clone()?);
        Ok(())
    }
    fn close(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(sock) = self.socket.lock().unwrap().take() {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }
}
struct Reader {
    control: Arc<ReadControl>,
    #[cfg(any(test, feature = "handoff-runtime"))]
    trial_cancel: Option<super::teardown_trial::Cancel>,
}
impl Reader {
    fn close(&self) {
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(cancel)=&self.trial_cancel { cancel.stop(); }
        self.control.close();
    }
}
impl Drop for Reader { fn drop(&mut self) { self.close(); } }
fn subscribe(epoch: u64, s: &Session, tx: mpsc::SyncSender<Input>) -> Result<Reader> {
    let url = format!("{}&CI=0&TYPE=xmlhttp", s.url("rpc"));
    let stop = Arc::new(ReadControl::default());
    let guard = Reader { control:stop.clone(), #[cfg(any(test, feature = "handoff-runtime"))] trial_cancel:None };
    thread::Builder::new()
        .name("events".into())
        .spawn(move || {
            let mut frames = Frames::default();
            let r = net::request_bound(
                &url,
                None,
                true,
                |part| {
                    if stop.cancelled.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    frames.feed(part, |e| {
                        tx.send(Input::Event(epoch, e)).map_err(|_| "closed".into())
                    })
                },
                || {},
                |sock| stop.attach(sock),
            );
            let _ = tx.send(Input::End(
                epoch,
                match r {
                    Err(e) => e.to_string(),
                    Ok(_) if frames.complete() => String::new(),
                    _ => "partial".into(),
                },
            ));
        })?;
    Ok(guard)
}
#[cfg(any(test, feature = "handoff-runtime"))]
fn subscribe_trial(epoch:u64,s:&Session,tx:mpsc::SyncSender<Input>,tasks:&Arc<super::teardown_trial::TaskGroup>) -> Result<Reader> {
    let url=format!("{}&CI=0&TYPE=xmlhttp",s.url("rpc"));
    let stop=Arc::new(ReadControl::default());
    let attached=stop.clone();
    let child_group=tasks.clone();
    let token=tasks.spawn("events-trial",move |cancel| {
        let _scope=net::trial_scope(child_group,Some(cancel.clone()));
        let mut frames=Frames::default();
        let r=net::request_bound(&url,None,true,|part| {
            if cancel.stopped() || attached.cancelled.load(Ordering::Acquire) { return Err("cancelled".into()); }
            frames.feed(part,|e|cancel.send(&tx,Input::Event(epoch,e)).map_err(|_|"closed".into()))
        },||{},|sock| {
            if cancel.stopped() { return Err("cancelled".into()); }
            attached.attach(sock)
        });
        let _=cancel.send(&tx,Input::End(epoch,match r {
            Err(e)=>e.to_string(),
            Ok(_) if frames.complete()=>String::new(),
            _=>"partial".into(),
        }));
    })?;
    Ok(Reader{control:stop,trial_cancel:Some(token)})
}
fn screen_joined(p: &mut Player, was_here: bool) -> bool {
    let joined = !was_here && p.screen_here();
    // A first roster received after valid receiver data must not refresh
    // the confirmed receiver timestamp. Preserve the existing initial
    // bind grace.
    if joined && !p.connected() {
        p.last = Instant::now();
    }
    joined
}
fn stalled(age: Duration, urgent: bool, playing: bool) -> bool {
    age >= Duration::from_millis(if urgent {
        1900
    } else if playing {
        5000
    } else {
        10500
    })
}
fn fast_auth(error: &str, live: bool, failures: u32) -> bool {
    live && failures == 0 && error == "HTTP 401"
}
fn session(p: &mut Player, commands: &mpsc::Receiver<Value>, s: Session) -> Result<()> {
    #[cfg(not(any(test, feature = "handoff-runtime")))]
    { session_inner(p,commands,s) }
    #[cfg(any(test, feature = "handoff-runtime"))]
    { session_inner(p,commands,s,None,None,&mut None) }
}
fn session_inner(p:&mut Player,commands:&mpsc::Receiver<Value>,mut s:Session,
                 #[cfg(any(test, feature = "handoff-runtime"))] tasks:Option<Arc<super::teardown_trial::TaskGroup>>,
                 #[cfg(any(test, feature = "handoff-runtime"))] worker:Option<&super::quiesce_trial::Worker>,
                 #[cfg(any(test, feature = "handoff-runtime"))] handoff:&mut Option<u64>) -> Result<()> {
    // All early returns (including partial spawn failure) cancel owned trial
    // tasks. The worker still retains the group and reaps outside quiescence.
    #[cfg(any(test, feature = "handoff-runtime"))]
    let _session_stop=tasks.as_ref().map(|t|super::teardown_trial::SessionStop(t.clone()));
    let (tx, rx) = mpsc::sync_channel(16);
    let make_writer=|events| {
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(group)=tasks.as_ref(){return writer_trial(events,group);}
        writer(events)
    };
    let make_reader=|epoch,session:&Session,events| {
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(group)=tasks.as_ref(){return subscribe_trial(epoch,session,events,group);}
        subscribe(epoch,session,events)
    };
    let mut post = make_writer(tx.clone())?;
    let mut probe = make_writer(tx.clone())?;
    let mut gate = Gate::default();
    let mut dispatch = |s: &mut Session, cmd: &str, args: &Value, kind: Kind,
                        automatic_ticket:Option<player::AutomaticWriteTicket>,control_ticket:Option<super::control_writes::WriteTicket>| -> Result<()> {
        // A stale/missing ticket cannot authorize an autoplay or automatic
        // seek POST. Manual seeks use no automatic reservation. Any
        // preparation/queue failure drops this exact ticket.
        if (cmd=="setAutoplayMode"||matches!(kind,Kind::AutoSeek))!=automatic_ticket.is_some()
            ||(matches!(kind,Kind::AutoSeek)&&cmd!="seekTo"){return Err("automatic write admission".into());}
        if matches!(kind,Kind::Probe)!=control_ticket.is_none()||matches!(kind,Kind::Probe)&&!matches!(cmd,"getVolume"|"getNowPlaying"){return Err("control write admission".into());}
        let (url, body) = s.prepare(cmd, args)?;
        let out = if matches!(kind, Kind::Probe) {
            // Only schedule a new probe when both workers are idle. Keep
            // both TLS sessions warm without extra keepalive requests.
            std::mem::swap(&mut post, &mut probe);
            &probe
        } else {
            &post
        };
        out.try_send(Post { url, body, kind, automatic_ticket,control_ticket })
            .map_err(|_| "writer unavailable".into())
    };
    let mut epoch = 0;
    let mut recovered = None;
    let mut reader = make_reader(epoch, &s, tx.clone())?;
    s.debug_reader = rustwrt_cast_core::survey_diag::ReaderEpoch::begin(p.debug_handle());
    let mut poll = Instant::now();
    let mut retry = 0;
    let mut opened = Instant::now();
    let mut volume = true;

    let mut volume_retry = Instant::now();
    let mut last_was_volume = false;
    // An idle TV can stay in Lounge without emitting playback updates.
    // Probe an unconfirmed bind promptly instead of waiting for a playback timeout.
    let mut waiting_for_playback = !p.connected();
    #[cfg(any(test, feature = "handoff-runtime"))]
    let mut sampled_prepare=None;
    loop {
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(group)=tasks.as_ref() { group.reap_finished(); }
        let mut trace_update=false;
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(Input::Event(id, e)) if id == epoch => {
                let was_ad = p.in_ad();
                let screen_was_here = p.screen_here();
                s.apply(e, p)?;
                trace_update=true;
                retry = 0;
                if screen_joined(p, screen_was_here) {
                    poll = Instant::now();
                    volume = true;
                }
                poll = poll.min(Instant::now() + p.probe_period());
                if was_ad != p.in_ad() {
                    // Ad exit: confirm main content now, not after a
                    // fixed delay, so an owned-mute restore is not
                    // gated on the next periodic probe. Ad entry:
                    // refresh volume immediately; a long main video
                    // makes the last sample stale exactly when an
                    // Aggressive mute decision is due.
                    poll = Instant::now();
                    if p.in_ad() {
                        volume = true;
                        volume_retry = Instant::now();
                    }
                }
            }
            Ok(Input::ProbeWritten(t)) => {
                gate.written = Some(t);
            }
            Ok(Input::Done(kind, err)) => {
                gate.finish(kind);
                if matches!(kind,Kind::Auto|Kind::AutoSeek|Kind::AutoVolume){p.observe_auto_transport(matches!(kind,Kind::AutoVolume),err.is_none());}
                let group=match kind{Kind::Auto|Kind::AutoSeek=>Some("auto"),Kind::AutoVolume=>Some("auto_volume"),Kind::Manual|Kind::ManualUndo=>Some("manual"),Kind::Probe=>None};
                if let Some(group)=group{p.debug_command("command_transport_result",group,None,None,Some(err.is_none()));}
                if matches!(kind, Kind::ManualUndo){p.undo_return_transport(err.is_none());}
                if matches!(kind, Kind::AutoSeek){p.auto_seek_transport(err.is_none());}
                if matches!(kind, Kind::Manual|Kind::ManualUndo) {
                    p.delivered(err.is_none());
                }
                if matches!(kind, Kind::Auto) && err.is_some() {p.auto_command_failed("auto");}
                if matches!(kind, Kind::AutoVolume) && err.is_some() {
                    p.auto_command_failed("setVolume");
                }
                p.debug_snapshot();
                if let Some(reason) = err {
                    if reason == "HTTP 401" {
                        eprintln!(
                            "Lounge 401 on {}",
                            if matches!(kind, Kind::Probe) {
                                "probe"
                            } else {
                                "control"
                            }
                        );
                    }
                    if reason.starts_with("HTTP 4") {
                        return Err(reason.into());
                    }
                    poll = Instant::now() + Duration::from_millis(250);
                    if matches!(kind, Kind::Probe) {
                        volume_retry = poll;
                    }
                }
            }
            Ok(Input::End(id, reason)) if id == epoch => {
                drop(s.debug_reader.take());
                if reason == "HTTP 401" {
                    eprintln!("Lounge 401 on event stream");
                }
                if reason.starts_with("HTTP 4") {
                    return Err(reason.into());
                }
                if opened.elapsed().as_secs() < 2 || !reason.is_empty() {
                    retry += 1
                } else {
                    retry = 0
                }
                if retry > 2 {
                    return Err("stream".into());
                }
                if retry > 0 {
                    thread::sleep(Duration::from_millis(200 * retry))
                }
                reader.close();
                epoch += 1;
                p.invalidate_command_timing();
                reader = make_reader(epoch, &s, tx.clone())?;
                s.debug_reader =
                    rustwrt_cast_core::survey_diag::ReaderEpoch::begin(p.debug_handle());
                opened = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("reader".into()),
            _ => {}
        }
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(w)=worker{w.set_hint(!gate.control && p.handoff_online_candidate());}
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some((w,generation))=worker.and_then(|w|w.requested_generation().map(|g|(w,g))) {
            let eligible=!gate.control && !gate.probe && p.handoff_online_clean();
            if w.offer_online(generation,eligible){
                // No command is sent to the TV. Close the old receive
                // stream and cancel idle writers; the outer worker proves
                // actual joins before it can park for this generation.
                *handoff=Some(generation);
                reader.close();
                return Err("controlled handoff boundary".into());
            }
            // Stay online and consume receiver events while other workers
            // reach a boundary; no new commands are scheduled during the
            // short clean offer. An ad/audio event withdraws it next loop.
            if eligible {continue;}
            if sampled_prepare!=Some(generation) && !p.in_ad() && !p.audio_waiting(){
                sampled_prepare=Some(generation);
                poll=Instant::now();volume=true;volume_retry=poll;
            }
        }
        if p.connected() {
            waiting_for_playback = false;
        }
        if p.awaiting_volume() && Instant::now() >= volume_retry {
            volume = true;
        }
        if p.last.elapsed().as_secs() >= p.signal_timeout(waiting_for_playback) {
            return Err("stale".into());
        }
        // Replace only the receive stream; AID deduplicates resumed frames.
        // Ignore late errors and frames from the superseded reader.
        if !waiting_for_playback
            && recovered != Some(p.last)
            && stalled(
                p.last.elapsed(),
                p.audio_waiting() || p.in_ad(),
                p.playing(),
            )
            && opened.elapsed() >= Duration::from_millis(1500)
        {
            recovered = Some(p.last);
            drop(s.debug_reader.take());
            reader.close();
            epoch += 1;
                p.invalidate_command_timing();
            reader = make_reader(epoch, &s, tx.clone())?;
            s.debug_reader =
                rustwrt_cast_core::survey_diag::ReaderEpoch::begin(p.debug_handle());
            opened = Instant::now();
            poll = opened;
            volume = true;
            volume_retry = opened;
            eprintln!(
                "Lounge resuming event stream after {} ms",
                p.last.elapsed().as_millis()
            );
        }
        if !gate.ready(p.audio_urgent()) {
            p.refresh_ad();
            continue;
        }
        let action=p.select_action(gate.probe);
        if trace_update||p.in_ad()||action.is_some(){p.debug_snapshot();}
        if let Some((cmd, args)) = action {
            let automatic_ticket=if cmd=="setAutoplayMode" {
                Some(p.take_autoplay_ticket().ok_or("autoplay reservation unavailable")?)
            }else if cmd=="seekTo"{
                Some(p.take_seek_write_ticket().ok_or("seek reservation unavailable")?)
            }else{None};
            dispatch(
                &mut s,
                &cmd,
                &args,
                if cmd == "setVolume" {
                    Kind::AutoVolume
                } else if cmd=="seekTo"{
                    Kind::AutoSeek
                } else {
                    Kind::Auto
                },
                automatic_ticket,
                Some(p.take_control_write_ticket().ok_or("control reservation unavailable")?),
            )?;
            p.observe_auto_queued(&cmd,args["muted"].as_bool());
            gate.control = true;
            p.debug_command("command_queued",if cmd=="setVolume"{"auto_volume"}else{"auto"},Some(&cmd),args["muted"].as_bool(),None);
            if cmd == "setVolume" {
                // Wait briefly for a pushed acknowledgement before querying.
                volume = false;
                volume_retry = Instant::now() + Duration::from_millis(250);
            }
            if cmd == "skipAd" || cmd == "seekTo" {
                poll = Instant::now() + Duration::from_millis(300);
            }
            continue;
        }
        if gate.probe {
            continue;
        }
        // A stale/unknown volume sample at ad start outranks queued
        // manual work for one read-only probe; otherwise the mute
        // decision can starve behind unrelated commands.
        if p.in_ad() && p.awaiting_volume() && Instant::now() >= volume_retry {
            dispatch(&mut s, "getVolume", &json!({}), Kind::Probe,None,None)?;
            gate.probe = true;
            last_was_volume = true;
            volume = false;
            volume_retry = Instant::now() + Duration::from_millis(550);
            continue;
        }
        if let Ok(req) = commands.try_recv() {
            let undo=req["action"]=="undo_segment";
            if let Some((name, args)) = p.manual(req) {
                dispatch(&mut s, &name, &args, if undo{Kind::ManualUndo}else{Kind::Manual},None,Some(p.take_control_write_ticket().ok_or("control reservation unavailable")?))?;
                gate.control = true;
                p.debug_command("command_queued","manual",Some(&name),args["muted"].as_bool(),None);
                if name == "setVolume" {
                    volume = true
                }
                poll = Instant::now();
            }
        } else {
            let audio_check = p.audio_waiting() && Instant::now() >= volume_retry;
            if audio_check || volume || Instant::now() >= poll {
                let ask_volume = (audio_check || volume)
                    && (!last_was_volume
                        || Instant::now() < poll
                        || p.awaiting_volume());
                last_was_volume = ask_volume;
                let query = if ask_volume {
                    "getVolume"
                } else {
                    "getNowPlaying"
                };
                dispatch(&mut s, query, &json!({}), Kind::Probe,None,None)?;
                gate.probe = true;
                if ask_volume {
                    volume_retry = Instant::now()
                        + Duration::from_millis(if p.in_ad() || audio_check { 550 } else { 1800 });
                    volume = false;
                } else {
                    poll = Instant::now() + p.probe_period();
                }
            }
        }
        std::hint::black_box(&reader);
    }
}
struct RetryPlan {
    reason: &'static str,
    wait_ms: u64,
    retry_count: u32,
    clear_token: bool,
    direct_bind: bool,
}
/// Map a session failure to the separate reason/retry fields. The
/// connection value itself is always "disconnected" here; backoff
/// remains fast for offline TVs; auth/direct-bind recovery stays unchanged.
fn retry_plan(
    error: &str,
    was_connected: bool,
    urgent_refresh: bool,
    failures: &mut u32,
    retry_count: &mut u32,
) -> RetryPlan {
    if was_connected {
        *failures = 0;
        *retry_count = 0;
    }
    let mut clear_token = false;
    let mut direct_bind = false;
    let reason = match error {
        "offline" | "offline:compromisedReceiver" | "offline:screenDisconnected"
        | "offline:stop" | "screen_missing" => "offline",
        "auth" | "HTTP 401" | "HTTP 403" => {
            clear_token = true;
            "auth_error"
        }
        "stale" | "stream" | "HTTP 400" => {
            if *failures == 0 {
                direct_bind = true;
            } else if *failures == 1 {
                clear_token = true;
            }
            "network_error"
        }
        _ => "network_error",
    };
    *retry_count = retry_count.saturating_add(1);
    let wait_ms = if urgent_refresh {
        0
    } else if reason == "offline" {
        *failures = 0;
        1000
    } else {
        *failures = (*failures + 1).min(6);
        (200u64 << (*failures - 1)).min(1500)
    };
    RetryPlan { reason, wait_ms, retry_count: *retry_count, clear_token, direct_bind }
}
pub fn run(p: &mut Player, commands: mpsc::Receiver<Value>, screen: String, controller: String) {
    #[cfg(not(any(test, feature = "handoff-runtime")))]
    run_loop(p, commands, screen, controller);
    #[cfg(any(test, feature = "handoff-runtime"))]
    run_loop(p, commands, screen, controller, None);
}
#[cfg(feature = "handoff-runtime")]
pub(super) fn run_with_gate(p: &mut Player, commands: mpsc::Receiver<Value>, screen: String, controller: String,
                           worker: super::quiesce_trial::Worker) {
    run_loop(p, commands, screen, controller, Some(worker));
}
fn run_loop(p: &mut Player, commands: mpsc::Receiver<Value>, screen: String, controller: String,
            #[cfg(any(test, feature = "handoff-runtime"))] mut trial: Option<super::quiesce_trial::Worker>) {
    #[cfg(any(test, feature = "handoff-runtime"))]
    let _scope=trial.as_ref().map(|t|{
        p.attach_trial_metadata(t.tasks.clone());
        net::trial_scope(t.tasks.clone(),None)
    });
    let mut renewed = Instant::now();
    let mut token = String::new();
    let mut auth_name_fields = Value::Null;
    let mut failures = 0u32;
    let mut retry_count = 0u32;
    let mut direct_bind = false;
    let mut last_error = String::new();
    let mut last_refresh: Option<Instant> = None;
    loop {
        p.refresh_statistics();
        // Synchronized admission for THIS actual auth -> availability -> bind
        // -> session attempt. The worker owns the lease until cleanup is
        // complete. The runtime feature attaches this gate during real startup.
        #[cfg(any(test, feature = "handoff-runtime"))]
        let trial_lease = trial.as_mut().map(|t| t.enter(p.handoff_trial_clean())
            .expect("trial worker admission"));
        #[cfg(any(test, feature = "handoff-runtime"))]
        let mut explicit_offline = None;
        #[cfg(any(test, feature = "handoff-runtime"))]
        let mut handoff=None;
        let outcome = (|| -> Result<()> {
            #[cfg(any(test, feature = "handoff-runtime"))]
            if trial.as_ref().is_some_and(|t|!t.wait_prebind_transport(Duration::ZERO)) {
                // Do not start another auth/availability dial while the old
                // transport tasks (including a losing handshake) still own
                // resources. The outer retry releases the gate then reaps.
                return Err("trial transport draining".into());
            }
            p.debug_phase("attempt_started",None,None,None);
            if token.is_empty() || renewed.elapsed().as_secs() > 1800 {
                p.debug_phase("auth_started",None,None,None);
                (token, auth_name_fields) = auth_with_name_fields(&screen)?;
                p.debug_phase("auth_accepted",None,None,None);
                renewed = Instant::now();
            }
            // A recent successful bind already proved availability. Retry once
            // with the same token before paying for another availability lookup.
            let mut availability_name_fields = Value::Null;
            if !std::mem::take(&mut direct_bind) {
                p.debug_phase("availability_started",None,None,None);
                let response=availability_response(&token)?;
                availability_name_fields = lookup_name_fields(&response,&screen,&token,false);
                #[cfg(any(test, feature = "handoff-runtime"))]
                if trial.is_some() && trial_explicit_offline(&response,&screen,&token) {
                    explicit_offline=Some(Instant::now());
                }
                if !available(&response,&screen,&token) {
                    p.debug_phase("availability_not_confirmed",None,None,None);
                    if renewed.elapsed().as_secs() > 120 {
                        token.clear();
                        auth_name_fields=Value::Null;
                    }
                    return Err("offline".into());
                }
                p.debug_phase("availability_confirmed",None,None,None);
            }
            p.reset();
            p.observe_name_lookup_fields(&auth_name_fields,&availability_name_fields);
            // Prior bind invalidates the earlier offline proof. The trial
            // can restore it only with fresh explicit offline and complete
            // retained-task/audio/idle-close evidence, never drop == join.
            #[cfg(any(test, feature = "handoff-runtime"))]
            if let Some(t)=trial.as_mut() {
                // Never initiate a new binding while a retained old writer
                // or reader might still act. This is restricted to retained-task mode.
                // auth/availability may have created retained TLS dial
                // handles during this attempt. Joining them now is essential:
                // a fresh successful TLS dial otherwise makes drained() false
                // forever on every retry, even when its thread has exited.
                // A racing loser is allowed a bounded drain without issuing
                // another request; never start a bind with a live handle.
                if !t.wait_prebind_transport(Duration::from_secs(3)) { return Err("trial transport draining".into()); }
                t.started_bind();
            }
            p.debug_phase("bind_started",None,None,None);
            let s = bind(p, &screen, &controller, &token)?;
            p.debug_phase("bind_accepted",None,None,None);
            p.last = Instant::now();
            #[cfg(any(test, feature = "handoff-runtime"))]
            if let Some(t)=trial.as_ref() {
                return session_inner(p,&commands,s,Some(t.tasks.clone()),Some(t),&mut handoff);
            }
            session(p, &commands, s)
        })();
        let error = outcome.unwrap_err().to_string();
        let urgent_refresh = fast_auth(&error, p.connected(), failures)
            && last_refresh.is_none_or(|t| t.elapsed().as_secs() >= 30);
        if urgent_refresh {
            last_refresh = Some(Instant::now());
            direct_bind = true;
        }
        let plan = retry_plan(
            &error,
            p.connected(),
            urgent_refresh,
            &mut failures,
            &mut retry_count,
        );
        if plan.clear_token {
            token.clear();
            auth_name_fields=Value::Null;
        }
        if plan.direct_bind {
            direct_bind = true;
        }
        // Disconnected immediately, with reason/counter/timer apart.
        #[cfg(any(test, feature = "handoff-runtime"))]
        let clean_before_reset=if handoff.is_some(){p.handoff_online_clean()}else{p.handoff_trial_clean()};
        p.reset();
        p.set_retry(plan.retry_count, plan.wait_ms, plan.reason);
        #[cfg(any(test, feature = "handoff-runtime"))]
        let mut trial_discarded=false;
        while commands.try_recv().is_ok() {
            #[cfg(any(test, feature = "handoff-runtime"))]
            {trial_discarded=true;}
        }
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(t)=trial.as_mut() {
            // Keep the same-origin HTTPS transport across read-only offline
            // retries only with no previous binding/retained ownership. A
            // prepare closes it at gate admission, before any worker parks.
            // Prior bindings still require actual idle close, fresh explicit
            // offline evidence and task joins before retiring their latch.
            if let Some(generation)=handoff {
                drop(net::take_idle());
                let drained=t.drain_for(generation);
                t.finish_controlled(generation,clean_before_reset,p.handoff_trial_clean(),trial_discarded,drained);
            }else{
                t.tasks.reap_finished();
                let clean_after=p.handoff_trial_clean();
                if plan.reason=="offline" && t.can_keep_idle(clean_before_reset,clean_after,trial_discarded){
                    // Do not publish an offline certificate with idle TLS open.
                    t.finish(None,clean_before_reset,clean_after,trial_discarded);
                }else{
                    drop(net::take_idle());
                    t.finish_certified(explicit_offline,clean_before_reset,clean_after,trial_discarded,true);
                }
            }
        }
        #[cfg(any(test, feature = "handoff-runtime"))]
        drop(trial_lease);
        let wait = plan.wait_ms;
        let category = match error.as_str() {
            "auth" | "stale" | "stream" | "screen_missing" | "bind" | "connect" | "TLS handshake" | "offline"
            | "offline:compromisedReceiver" | "offline:screenDisconnected" | "offline:stop"
            | "trial transport draining" => {
                error.as_str()
            }
            _ if error.starts_with("HTTP ") && error.len() == 8 => error.as_str(),
            _ => "transport",
        };
        if (plan.reason != "offline" && (failures <= 3 || last_error != category))
            || (category.starts_with("offline:") && last_error != category) {
            eprintln!(
                "Lounge disconnected ({category}), retry {} in {wait} ms",
                plan.retry_count
            );
        }
        last_error = category.to_owned();
        #[cfg(any(test, feature = "handoff-runtime"))]
        if let Some(t)=trial.as_ref(){t.wait_retry(Duration::from_millis(wait),p.handoff_trial_clean());continue;}
        thread::sleep(Duration::from_millis(wait));
    }
}
#[test]
fn quiesce_trial_availability_requires_explicit_matching_offline_response() {
    let screen="screen";
    let token="token";
    let proof=|v:&Value| trial_explicit_offline(v,screen,token);
    assert!(proof(&json!({"screens":[{"status":"offline","screenId":screen,"loungeToken":token}]})));
    assert!(proof(&json!({"screens":[{"status":"offline","loungeToken":token}]})));
    for v in [
        json!({}),json!({"screens":[]}),json!({"screens":null}),
        json!({"screens":[{"status":"offline"}]}),
        json!({"screens":[{"status":"offline","screenId":screen,"loungeToken":"wrong"}]}),
        json!({"screens":[{"status":"online","screenId":screen}]}),
        json!({"screens":[{"status":"unknown","screenId":screen}]}),
        json!({"screens":[{"status":"offline","screenId":screen},{"status":"online","loungeToken":token}]}),
    ] { assert!(!proof(&v)); }
    // Preserve legacy semantics, but never use its false result as proof.
    assert!(!available(&json!({}),screen,token));
    assert!(available(&json!({"screens":[{"status":"online"}]}),screen,token));
}

// Exercise the same trial Player predicate, negative-response parser and
// Worker enter/finish hooks as run_loop, with synthetic availability only.
// No auth, actual network, socket, or exec is exercised.
#[test]
fn quiesce_trial_combined_offline_boundary_parks_without_new_attempt() -> Result<()> {
    use super::quiesce_trial::{Coordinator, Worker};
    let gate=Coordinator::new([1]);
    let mut worker=Worker::new(gate.clone(),1);
    let state=Arc::new(Mutex::new(json!({"connection":"disconnected","command_pending":false})));
    let mut p=Player::new(state,PathBuf::from("/nonexistent/test"),json!({}),0.)?;
    let lease=worker.enter(p.handoff_trial_clean()).unwrap();
    let response=json!({"screens":[{"status":"offline","screenId":"screen","loungeToken":"token"}]});
    let offline=trial_explicit_offline(&response,"screen","token").then(Instant::now);
    let clean_before=p.handoff_trial_clean();
    p.reset();p.set_retry(1,1000,"offline");
    worker.finish(offline,clean_before,p.handoff_trial_clean(),false);
    drop(lease);
    let g=gate.prepare(Duration::from_secs(2)).unwrap();
    let (tx,rx)=mpsc::channel();
    let join=thread::spawn(move||{
        let _next=worker.enter(p.handoff_trial_clean()).unwrap();
        tx.send(()).unwrap();
    });
    assert!(gate.wait_ready(g));
    assert!(rx.try_recv().is_err());
    assert!(gate.abort(g));
    join.join().unwrap();
    assert!(rx.try_recv().is_ok());
    Ok(())
}

#[cfg(test)]
#[test]
fn app_identity_uses_version_revision_and_same_registration_session_value()->Result<()>{
    assert_eq!(app_for("1.0.0",Some(1)),"khaiphan-sponsorblocktv-linux-1.0.0-r1");
    assert_eq!(app_for("2.1.3",Some(42)),"khaiphan-sponsorblocktv-linux-2.1.3-r42");
    assert_eq!(app_for("1.0.0",None),"khaiphan-sponsorblocktv-linux-1.0.0-dev");
    let expected=app_for(rustwrt_cast_core::identity::CORE_VERSION,
        option_env!("SBTV_BUILD_REVISION").and_then(|r|r.parse::<u32>().ok()));
    assert_eq!(app(),expected);
    let encoded=format!("app={}",net::encode(app()));
    let bind=registration_form("fixture","fixture-controller","fixture-token");
    assert_eq!(bind.split('&').filter(|x|*x==encoded.as_str()).count(),1);
    let mut s=Session{debug_reader:None,sid:"a".into(),gsession:"b".into(),aid:1,rid:1,offset:1,
        screen:"fixture-screen".into(),controller_id:"fixture-controller".into(),token:"fixture-token".into(),name:"fixture".into()};
    let subscription=s.url("rpc");
    let (command,_)=s.prepare("getNowPlaying",&json!({}))?;
    for url in [subscription,command,s.url("stop")]{
        assert_eq!(url.split_once('?').unwrap().1.split('&').filter(|x|*x==encoded.as_str()).count(),1);
    }
    Ok(())
}
#[test]
fn resume_and_disconnect() -> Result<()> {
    let mut p = Player::new(
        Arc::new(Mutex::new(json!({}))),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )?;
    let mut s = Session {
        debug_reader: None,
        sid: "a".into(),
        gsession: "b".into(),
        aid: 1,
        rid: 1,
        offset: 1,
        screen: "fixture-screen".into(), controller_id: "fixture-controller".into(), token: "dummy".into(),
        name: "test".into(),
    };
    s.apply(json!([2,["nowPlaying",{"state":1}]]), &mut p)?;
    s.apply(json!([2, ["loungeScreenDisconnected"]]), &mut p)?;
    assert!(s.url("rpc").contains("AID=2&"));
    assert!(p.connected());
    assert_eq!(s.apply(json!([3, ["loungeScreenDisconnected",{"reason":"compromisedReceiver"}]]), &mut p)
        .unwrap_err().to_string(), "offline:compromisedReceiver");
    // TV off: disconnected immediately, reason separate, no secret.
    assert!(!p.connected());
    assert_eq!(s.apply(json!([4, ["loungeScreenDisconnected",{"reason":"untrusted-secret-fixture"}]]), &mut p)
        .unwrap_err().to_string(), "offline:screenDisconnected");
    assert_eq!(s.apply(json!([5, ["stop"]]), &mut p)
        .unwrap_err().to_string(), "offline:stop");
    p.reset();
    assert!(!p.connected());
    Ok(())
}

#[test]
fn full_roster_screen_loss_is_immediate_but_initial_or_bad_roster_is_not() -> Result<()> {
    let mut p = Player::new(Arc::new(Mutex::new(json!({}))), PathBuf::from("/nonexistent/test"), json!({}), 0.)?;
    p.reset();
    let mut s = Session { debug_reader: None, sid: "a".into(), gsession: "b".into(), aid: 0, rid: 1, offset: 1, screen: "fixture-screen".into(), controller_id: "fixture-controller".into(), token: "dummy".into(), name: "test".into() };
    let event = |n, devices| json!([n, ["loungeStatus", {"devices": devices}]]);
    s.apply(event(1, json!([])), &mut p)?;
    assert!(p.waiting_for_screen());
    assert!(!p.connected());
    // Idle receiver data (state -1, no video) is connected, and a
    // first roster after it does not replace its liveness timestamp.
    s.apply(json!([2, ["nowPlaying", {"state": -1}]]), &mut p)?;
    assert!(p.connected());
    let old = Instant::now() - Duration::from_secs(10);
    p.last = old;
    s.apply(event(3, json!([{"type": "LOUNGE_SCREEN"}])), &mut p)?;
    assert!(screen_joined(&mut p, false));
    assert_eq!(p.last, old);
    s.apply(event(4, json!([null])), &mut p)?;
    s.apply(event(5, json!([{"type": "UNKNOWN"}])), &mut p)?;
    s.apply(event(3, json!([])), &mut p)?; // stale AID cannot remove screen
    assert!(p.screen_here());
    assert!(p.connected());
    assert_eq!(
        s.apply(event(6, json!([{"type": "REMOTE_CONTROL"}])), &mut p).unwrap_err().to_string(),
        "screen_missing"
    );
    assert!(!p.screen_here());
    assert!(!p.connected());
    p.reset();
    assert!(!p.connected());
    Ok(())
}

#[test]
fn debug_lounge_dedup_and_disconnect() -> Result<()> {
    let mut p = Player::new(Arc::new(Mutex::new(json!({}))), PathBuf::from("/nonexistent/test"), json!({}), 0.)?;
    let mut s = Session {
        sid: "a".into(), gsession: "b".into(), aid: 0, rid: 1, offset: 1,
        screen: "fixture-screen".into(), controller_id: "fixture-controller".into(), token: "dummy".into(), name: "test".into(),
        debug_reader: rustwrt_cast_core::survey_diag::ReaderEpoch::begin(p.debug_handle()),
    };
    let h=p.debug_handle();assert!(h.lock().unwrap().start().is_ok());
    s.apply(json!([1,["nowPlaying",{"state":1}]]),&mut p)?;
    let first=h.lock().unwrap().read()["records"].as_array().unwrap().len();
    s.apply(json!([1,["unknownEvent",{"state":1}]]),&mut p)?;
    assert_eq!(h.lock().unwrap().read()["records"].as_array().unwrap().len(),first);
    s.apply(json!([2,["onPremiumOfferStateChange",{"state":23,"canDismiss":true,"secret":"secret"}]]),&mut p)?;
    let read=h.lock().unwrap().read();
    assert!(read["records"].as_array().unwrap().iter().any(|r|r["event"]=="onPremiumOfferStateChange"));
    assert!(!read.to_string().contains("secret"));
    assert!(s.apply(json!([3,["loungeScreenDisconnected"]]),&mut p).is_err());
    let read=h.lock().unwrap().read();
    assert_eq!(read["active"],true);
    assert!(read["records"].as_array().unwrap().iter().any(|r|r["event"]=="receiver_disconnected"));
    Ok(())
}

#[cfg(test)]
pub mod fixture {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    static READS: AtomicUsize = AtomicUsize::new(0);
    static SKIPS: AtomicUsize = AtomicUsize::new(0);
    static ACTIVE_MUTATIONS:AtomicUsize=AtomicUsize::new(0);
    pub fn reply(
        url: &str,
        post: Option<&str>,
        mut send: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        // Separate synthetic playing fixture; no actual Lounge traffic or
        // playback mutations, and the reader remains live until cancelled.
        if url.contains("loungeIdToken=fixture-active") || post.is_some_and(|v|v.contains("loungeIdToken=fixture-active")){
            let mut frame=|events:Value|->Result<()> {
                let data=events.to_string();send(format!("{}\n{data}",data.len()).as_bytes())
            };
            if url.contains("RID=1&VER=8"){
                return frame(json!([[0,["c","session"]],[1,["S","global"]],[2,["nowPlaying",{"state":1}]]]));
            }
            if let Some(body)=post{
                if !body.contains("req0__sc=getVolume")&&!body.contains("req0__sc=getNowPlaying"){
                    ACTIVE_MUTATIONS.fetch_add(1,Ordering::SeqCst);
                }
                return Ok(());
            }
            frame(json!([[3,["onVolumeChanged",{"muted":false,"volume":32}]]]))?;
            for n in 4..64 {
                thread::sleep(Duration::from_millis(20));
                frame(json!([[n,["nowPlaying",{"state":1}]]]))?;
            }
            return Err("fixture reader did not stop".into());
        }
        let events = if url.contains("RID=1&VER=8") {
            json!([[0,["c","session"]],[1,["S","global"]],[2,["nowPlaying",{"state":"1"}]]])
        } else if let Some(body) = post {
            if body.contains("req0__sc=skipAd") {
                SKIPS.fetch_add(1, Ordering::SeqCst);
            }
            return Ok(());
        } else {
            match READS.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    assert!(url.contains("AID=2&"));
                    json!([[3,["adPlaying",{"isSkipEnabled":"false","isSkippable":true}]]])
                }
                1 => {
                    assert!(url.contains("AID=3&"));
                    let unlock=json!([[3,["loungeScreenDisconnected"]],[4,["onAdStateChange",{"isSkipEnabled":"true"}]]]).to_string();
                    send(format!("{}\n{unlock}", unlock.len()).as_bytes())?;
                    // The fixture TV only acknowledges a skip after receiving it.
                    for _ in 0..100 {
                        if SKIPS.load(Ordering::SeqCst) > 0 {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    json!([[5,["onAdStateChange",{"adState":"1082"}]],[6,["loungeScreenDisconnected"]]])
                }
                _ => return Err("unexpected subscription".into()),
            }
        };
        let data = events.to_string();
        let wire = format!("{}\n{data}", data.len());
        for part in wire.as_bytes().chunks(7) {
            send(part)?
        }
        Ok(())
    }
    #[test]
    fn active_playing_handoff_drains_real_session_without_playback_or_volume_write()->Result<()>{
        use super::super::quiesce_trial::{Coordinator,Worker};
        let coord=Coordinator::new([0]);
        let mut worker=Worker::new(coord.clone(),0);
        let state=Arc::new(Mutex::new(json!({"policy_overrides":{"mute_ads":"0","skip_ads":"0","skip_sponsorblock":"0"}})));
        let mut p=Player::new(state,PathBuf::from("/nonexistent/sbtv-active-stats"),json!({}),0.)?;
        p.reset();
        p.attach_trial_metadata(worker.tasks.clone());
        let (_tx,rx)=mpsc::sync_channel(1);
        let lease=worker.enter(p.handoff_trial_clean()).unwrap();
        worker.started_bind();
        let s=bind(&mut p,"fixture-screen","active-test","fixture-active")?;
        let generation=coord.prepare(Duration::from_secs(2)).unwrap();
        let mut boundary=None;
        let error=session_inner(&mut p,&rx,s,Some(worker.tasks.clone()),Some(&worker),&mut boundary).unwrap_err();
        assert_eq!(error.to_string(),"controlled handoff boundary");
        assert_eq!(boundary,Some(generation));
        assert!(p.playing() && p.handoff_online_clean());
        assert_eq!(ACTIVE_MUTATIONS.load(Ordering::SeqCst),0);
        p.reset();drop(net::take_idle());
        assert!(worker.drain_for(generation));
        worker.finish_controlled(generation,true,p.handoff_trial_clean(),false,true);
        drop(lease);
        let thread=thread::spawn(move||{let _lease=worker.enter(true).unwrap();});
        assert!(coord.wait_ready(generation));
        assert!(coord.abort(generation));thread.join().unwrap();
        Ok(())
    }
    #[test]
    fn reopens_stream_and_skips_once() -> Result<()> {
        let state = Arc::new(Mutex::new(json!({"policy_overrides":{"skip_ads":"1"}})));
        let mut p = Player::new(state, PathBuf::from("/nonexistent/stats"), json!({}), 0.)?;
        let (_tx, rx) = mpsc::sync_channel(1);
        let s = bind(&mut p, "fixture-screen", "test", "fixture")?;
        assert_eq!(session(&mut p, &rx, s).unwrap_err().to_string(), "offline:screenDisconnected");
        assert!(!p.connected());
        assert_eq!(READS.load(Ordering::SeqCst), 2);
        assert_eq!(SKIPS.load(Ordering::SeqCst), 1);
        assert!(!p.in_ad());
        Ok(())
    }
}

#[test]
fn no_screen_then_join() -> Result<()> {
    let mut p = Player::new(
        Arc::new(Mutex::new(json!({}))),
        PathBuf::from("/nonexistent/test"),
        json!({}),
        0.,
    )?;
    p.reset();
    p.event(
        "loungeStatus",
        &json!({"devices":[{"type":"REMOTE_CONTROL"}]}),
    );
    assert!(p.waiting_for_screen());
    assert_eq!(p.signal_timeout(true), 45);
    assert!(!p.connected());
    p.event(
        "loungeStatus",
        &json!({"devices":[{"type":"LOUNGE_SCREEN"}]}),
    );
    assert!(p.screen_here());
    assert_eq!(p.signal_timeout(true), 7);
    assert_eq!(p.probe_period().as_secs(), 1);
    p.event("nowPlaying", &json!({"state":1,"currentTime":0}));
    assert!(p.connected());
    Ok(())
}

#[test]
fn retry_plan_keeps_reason_counter_and_timer_separate() {
    let (mut f, mut r) = (0, 0);
    // TV off from a proven connection: 1s, including long offline periods,
    // while the retry counter keeps counting.
    let plan = retry_plan("offline:screenDisconnected", true, false, &mut f, &mut r);
    assert_eq!((plan.reason, plan.wait_ms, plan.retry_count), ("offline", 1000, 1));
    for i in 2..=3600 {
        let plan=retry_plan("offline", false, false, &mut f, &mut r);
        assert_eq!((plan.reason, plan.wait_ms, plan.retry_count), ("offline", 1000, i));
        assert!(!plan.clear_token && !plan.direct_bind);
    }
    assert_eq!(retry_plan("screen_missing", false, false, &mut f, &mut r).reason, "offline");
    // Auth: sanitized reason, token cleared, exponential backoff.
    let (mut f, mut r) = (0, 0);
    let plan = retry_plan("HTTP 401", true, false, &mut f, &mut r);
    assert_eq!((plan.reason, plan.wait_ms, plan.retry_count, plan.clear_token),
               ("auth_error", 200, 1, true));
    let plan = retry_plan("auth", false, false, &mut f, &mut r);
    assert_eq!((plan.wait_ms, plan.retry_count), (400, 2));
    // Urgent refresh: due now, backoff counter untouched.
    let plan = retry_plan("HTTP 401", true, true, &mut f, &mut r);
    assert_eq!((plan.wait_ms, plan.retry_count), (0, 1));
    assert_eq!(f, 0);
    // Stale stream recovery order is unchanged.
    let (mut f, mut r) = (0, 0);
    assert!(retry_plan("stale", false, false, &mut f, &mut r).direct_bind);
    assert!(retry_plan("stream", false, false, &mut f, &mut r).clear_token);
    // Unknown failures never leak their text into the reason.
    let plan = retry_plan("secret-token-fixture", false, false, &mut f, &mut r);
    assert_eq!(plan.reason, "network_error");
}
#[test]
fn exact_autoplay_post_owns_reservation_through_old_writer_and_failed_queue(){
    let make=|p:&mut Player|{
        assert_eq!(p.tick().unwrap().0,"setAutoplayMode");
        Post{url:String::new(),body:String::new(),kind:Kind::Auto,
            automatic_ticket:Some(p.take_autoplay_ticket().unwrap()),
            control_ticket:Some(p.take_control_write_ticket().unwrap())}
    };
    let mut p=player::autoplay_fixture();
    let (tx,rx)=mpsc::sync_channel::<Post>(1);
    assert!(tx.try_send(make(&mut p)).is_ok());
    let in_flight=rx.recv().ok().unwrap();
    p.reset();
    assert!(!p.handoff_trial_clean());
    drop(in_flight);p.refresh_statistics();
    assert!(p.handoff_trial_clean());

    let mut p=player::autoplay_fixture();
    let (tx,rx)=mpsc::sync_channel::<Post>(1);
    assert!(tx.try_send(make(&mut p)).is_ok());
    p.reset();
    assert!(!p.handoff_trial_clean());
    drop(rx);p.refresh_statistics(); // queued Post is discarded
    assert!(p.handoff_trial_clean());

    let mut p=player::autoplay_fixture();
    let (tx,rx)=mpsc::sync_channel::<Post>(1);
    drop(rx);
    let failed=tx.try_send(make(&mut p));
    assert!(failed.is_err());
    // The error owns the unqueued Post; dropping it (dispatch map_err)
    // releases the exact ticket, no transport was admitted.
    drop(failed);p.reset();
    assert!(p.handoff_trial_clean());
}
#[test]
fn urgent_control_only_after_probe_written() {
    let mut gate = Gate {
        probe: true,
        ..Gate::default()
    };
    assert!(!gate.ready(true));
    gate.written = Some(Instant::now());
    assert!(!gate.ready(true));
    gate.written = Some(Instant::now() - Duration::from_millis(130));
    assert!(gate.ready(true));
    assert!(!gate.ready(false));
    gate.control = true;
    assert!(!gate.ready(true));
    gate.finish(Kind::Probe);
    assert!(!gate.ready(true));
    assert!(gate.written.is_none());
    gate.finish(Kind::Auto);
    assert!(gate.ready(false));
}
#[test]
fn early_control_completion_cannot_start_second_probe() {
    let mut gate = Gate {
        probe: true,
        control: true,
        written: Some(Instant::now()),
    };
    gate.finish(Kind::Auto);
    assert!(!gate.ready(false));
    gate.finish(Kind::Probe);
    assert!(gate.ready(false));
}

#[test]
fn volume_verification_keeps_request_sequence() -> Result<()> {
    let mut s = Session {
        debug_reader: None,
        sid: "a".into(),
        gsession: "b".into(),
        aid: 2,
        rid: 1,
        offset: 1,
        screen: "fixture-screen".into(), controller_id: "fixture-controller".into(), token: "test".into(),
        name: "test".into(),
    };
    for (i, m) in [true, false].iter().enumerate() {
        let (url, b) = s.prepare("setVolume", &json!({"volume":50,"muted":m}))?;
        assert!(url.ends_with(&format!("RID={}", i + 2)));
        assert!(b.starts_with(&format!("count=2&ofs={}&req0__sc=setVolume", 1 + i * 2)));
        assert!(b.ends_with("&req1__sc=getVolume"));
    }
    let (url, b) = s.prepare("next", &json!({}))?;
    assert!(url.ends_with("RID=4"));
    assert_eq!(b, "count=1&ofs=5&req0__sc=next");
    Ok(())
}
#[test]
fn silence_budget() {
    assert!(!stalled(Duration::from_millis(1700), true, false));
    assert!(stalled(Duration::from_secs(2), true, false));
    assert!(!stalled(Duration::from_secs(3), false, true));
    assert!(stalled(Duration::from_secs(5), false, true));
    assert!(!stalled(Duration::from_secs(7), false, false));
}
#[test]
fn refresh_only_live_unauthorized() {
    assert!(fast_auth("HTTP 401", true, 0));
    assert!(!fast_auth("HTTP 401", false, 0));
    assert!(!fast_auth("HTTP 401", true, 1));
    assert!(!fast_auth("HTTP 403", true, 0));
}

#[test]
fn reader_shutdown_interrupts_idle_stream() -> Result<()> {
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let sock = TcpStream::connect(listener.local_addr()?)?;
    let (mut peer, _) = listener.accept()?;
    peer.set_read_timeout(Some(Duration::from_secs(1)))?;
    let ctl = Arc::new(ReadControl::default());
    ctl.attach(&sock)?;
    drop(Reader { control: ctl.clone(), trial_cancel: None });
    assert_eq!(peer.read(&mut [0; 1])?, 0);
    assert!(ctl.attach(&sock).is_err());
    Ok(())
}

#[test]
fn receiver_name_requires_current_authenticated_roster_and_receiver_evidence() -> Result<()> {
    let state = Arc::new(Mutex::new(json!({})));
    let mut p = Player::new(state.clone(), PathBuf::from("/nonexistent/test"), json!({}), 0.)?;
    p.reset();
    let mut s = Session {
        debug_reader: None, sid: "fixture-sid".into(), gsession: "fixture-session".into(),
        aid: 0, rid: 1, offset: 1, token: "fixture-private-token".into(),
        screen: "fixture-screen".into(), controller_id: "fixture-controller-id".into(),
        name: "test".into(),
    };
    let event = |seq: i64, devices: Value| json!([seq,["loungeStatus",{"devices":devices}]]);
    let name = "google sdk_google_atv64_amati_x86_64";
    s.apply(event(1, json!([
        {"type":"LOUNGE_SCREEN","screenId":"fixture-screen","name":name},
        {"type":"REMOTE_CONTROL","name":"Not the TV"}
    ])), &mut p)?;
    assert!(!p.connected());
    assert!(state.lock().unwrap()["reported_name"].is_null());
    s.apply(json!([2,["nowPlaying",{"state":1}]]), &mut p)?;
    assert!(p.connected());
    {
        let st = state.lock().unwrap();
        assert_eq!(st["reported_name"],name);
        assert_eq!(st["reported_name_source"],"lounge_receiver");
        assert_eq!(st["reported_name_status"],"available");
    }
    // A stale roster cannot overwrite the current session name.
    s.apply(event(1,json!([{"type":"LOUNGE_SCREEN","name":"Stale name"}])),&mut p)?;
    assert_eq!(state.lock().unwrap()["reported_name"],name);
    // Roster without explicit screenId is scoped by the authenticated
    // session, never by the unrelated device id.
    s.apply(event(3,json!([{"type":"LOUNGE_SCREEN","id":"endpoint-id","name":"Living room"}]).to_string().into()),&mut p)?;
    assert_eq!(state.lock().unwrap()["reported_name"],"Living room");
    let cases = [
        (json!([{"type":"LOUNGE_SCREEN","name":"YouTube on TV"}]), "generic"),
        (json!([{"type":"LOUNGE_SCREEN","screenId":"wrong","name":"Other TV"}]), "identity_mismatch"),
        (json!([{"type":"LOUNGE_SCREEN","screenId":null,"name":"Other TV"}]), "identity_mismatch"),
        (json!([{"type":"LOUNGE_SCREEN","name":"One"},{"type":"LOUNGE_SCREEN","name":"Two"}]), "ambiguous"),
        (json!([{"type":"LOUNGE_SCREEN","name":"One","deviceName":"Two"}]), "ambiguous"),
        (json!([{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","name":"Other controller"}]), "absent"),
        (json!([{"type":"LOUNGE_SCREEN","name":"fixture-private-token"}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","name":"prefix fixture-screen"}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","id":"endpoint-id","name":"endpoint-id"}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","name":"https://example.invalid"}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","name":"bad\u{202E}name"}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","name":"bad\nname"}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","name":"n".repeat(101)}]), "rejected"),
        (json!([{"type":"LOUNGE_SCREEN","name":"0123456789abcdef0123456789abcdef"}]), "rejected"),
        (json!([null]), "rejected"),
    ];
    for (i,(roster,reason)) in cases.into_iter().enumerate() {
        s.apply(event(4+i as i64,roster),&mut p)?;
        let st=state.lock().unwrap();
        assert!(st["reported_name"].is_null(),"{reason}");
        assert!(st["reported_name_source"].is_null(),"{reason}");
        assert_eq!(st["reported_name_status"],reason);
    }
    s.apply(event(30,json!([{"type":"LOUNGE_SCREEN","name":"  Phòng khách  "}])),&mut p)?;
    assert_eq!(state.lock().unwrap()["reported_name"],"Phòng khách");
    // Recognized full roster removal clears metadata immediately.
    assert!(s.apply(event(31,json!([{"type":"REMOTE_CONTROL","name":"Controller"}])),&mut p).is_err());
    assert!(state.lock().unwrap()["reported_name"].is_null());
    p.reset();
    p.event("nowPlaying",&json!({"state":1}));
    assert!(state.lock().unwrap()["reported_name"].is_null());
    assert_eq!(state.lock().unwrap()["reported_name_status"],"unobserved");
    Ok(())
}

#[test]
fn receiver_aliases_are_consistent_and_lookup_fields_never_return_names() -> Result<()> {
    let state=Arc::new(Mutex::new(json!({})));
    let mut p=Player::new(state.clone(),PathBuf::from("/nonexistent/test"),json!({}),0.)?;
    p.reset();
    let mut s=Session {
        debug_reader:None,sid:"fixture-sid".into(),gsession:"fixture-session".into(),
        aid:0,rid:1,offset:1,token:"fixture-token".into(),screen:"fixture-screen".into(),
        controller_id:"fixture-controller".into(),name:"test".into(),
    };
    let expected_name="google sdk_google_atv64_amati_x86_64";
    let event=|seq:i64,row:Value|json!([seq,["loungeStatus",{"devices":[row,{"type":"REMOTE_CONTROL","deviceName":"Not the TV"}]}]]);
    s.apply(event(1,json!({"type":"LOUNGE_SCREEN","name":"YouTube on TV","screenName":expected_name})),&mut p)?;
    assert!(state.lock().unwrap()["reported_name"].is_null());
    s.apply(json!([2,["nowPlaying",{"state":1}]]),&mut p)?;
    {
        let st=state.lock().unwrap();
        assert_eq!(st["reported_name"],expected_name);
        assert_eq!(st["reported_name_fields"],json!({"name":"generic","screenName":"distinct","deviceName":"absent"}));
    }
    let cases=[
        (json!({"type":"LOUNGE_SCREEN","deviceName":expected_name}),Some(expected_name),"available",json!({"name":"absent","screenName":"absent","deviceName":"distinct"})),
        (json!({"type":"LOUNGE_SCREEN","name":"YouTube on TV","screenName":expected_name,"deviceName":expected_name}),Some(expected_name),"available",json!({"name":"generic","screenName":"distinct","deviceName":"distinct"})),
        (json!({"type":"LOUNGE_SCREEN","name":"YouTube on TV","screenName":"One","deviceName":"Two"}),None,"ambiguous",json!({"name":"generic","screenName":"conflict","deviceName":"conflict"})),
        (json!({"type":"LOUNGE_SCREEN","name":"YouTube on TV","deviceName":"fixture-token","screenName":expected_name}),None,"rejected",json!({"name":"generic","screenName":"distinct","deviceName":"rejected"})),
        (json!({"type":"LOUNGE_SCREEN","name":"YouTube on TV","deviceName":"YouTube"}),None,"generic",json!({"name":"generic","screenName":"absent","deviceName":"generic"})),
        (json!({"type":"LOUNGE_SCREEN","screenId":"wrong","deviceName":expected_name}),None,"identity_mismatch",Value::Null),
    ];
    for (i,(row,want,status,fields)) in cases.into_iter().enumerate() {
        s.apply(event(3+i as i64,row),&mut p)?;
        let st=state.lock().unwrap();
        assert_eq!(st["reported_name"],json!(want));
        assert_eq!(st["reported_name_status"],status);
        assert_eq!(st["reported_name_fields"],fields);
    }
    let response=json!({"screens":[{"screenId":"fixture-screen","loungeToken":"fixture-token","name":"YouTube on TV","deviceName":expected_name}]});
    let fields=json!({"name":"generic","screenName":"absent","deviceName":"distinct"});
    assert_eq!(lookup_name_fields(&response,"fixture-screen","fixture-token",true),fields);
    assert_eq!(lookup_name_fields(&response,"fixture-screen","fixture-token",false),fields);
    assert!(lookup_name_fields(&response,"wrong","fixture-token",true).is_null());
    assert!(lookup_name_fields(&response,"fixture-screen","wrong",false).is_null());
    assert!(lookup_name_fields(&json!({"screens":[{"status":"online","deviceName":expected_name}]}),"fixture-screen","fixture-token",false).is_null());
    assert_eq!(lookup_name_fields(&json!({"screens":[{"screenId":"fixture-screen","deviceName":expected_name}]}),"fixture-screen","fixture-token",false),
        json!({"name":"absent","screenName":"absent","deviceName":"distinct"}));
    assert!(lookup_name_fields(&json!({"screens":[response["screens"][0].clone(),response["screens"][0].clone()]}),"fixture-screen","fixture-token",true).is_null());
    p.observe_name_lookup_fields(&fields,&fields);
    let st=state.lock().unwrap();
    assert!(st["reported_name"].is_null(),"lookup names are not adopted");
    assert_eq!(st["reported_name_auth_fields"],fields);
    assert_eq!(st["reported_name_availability_fields"],fields);
    drop(st);
    p.reset();
    let st=state.lock().unwrap();
    assert!(st["reported_name_fields"].is_null());
    assert!(st["reported_name_auth_fields"].is_null());
    assert!(st["reported_name_availability_fields"].is_null());
    Ok(())
}

#[test]
fn receiver_device_info_fallback_is_authenticated_bounded_and_current() -> Result<()> {
    let state=Arc::new(Mutex::new(json!({})));
    let mut p=Player::new(state.clone(),PathBuf::from("/nonexistent/test"),json!({}),0.)?;
    p.reset();
    let mut s=Session{
        debug_reader:None,sid:"fixture-sid".into(),gsession:"fixture-session".into(),
        aid:0,rid:1,offset:1,token:"fixture-private-token".into(),screen:"fixture-screen".into(),
        controller_id:"fixture-controller".into(),name:"test".into()
    };
    let info=json!({"brand":"google","model":"sdk_google_atv64_amati_x86_64","other":"private fixture"});
    let expected="google sdk_google_atv64_amati_x86_64";
    let event=|seq:i64,rows:Value|json!([seq,["loungeStatus",{"devices":rows}]]);
    s.apply(event(1,json!([{"type":"LOUNGE_SCREEN","screenId":"fixture-screen","name":"YouTube on TV","deviceInfo":info.to_string()}])),&mut p)?;
    assert!(!p.connected());
    assert!(state.lock().unwrap()["reported_name"].is_null());
    s.apply(json!([2,["nowPlaying",{"state":1}]]),&mut p)?;
    {
        let st=state.lock().unwrap();
        assert_eq!(st["reported_name"],expected);
        assert_eq!(st["reported_name_source"],"lounge_device_info");
        assert_eq!(st["reported_name_status"],"available");
        assert_eq!(st["reported_name_device_info_status"],"available");
        assert_eq!(st["reported_name_device_info_fields"],json!({"brand":"distinct","model":"distinct"}));
        assert!(st.get("deviceInfo").is_none());
        assert!(!st.to_string().contains("private fixture"));
    }
    let cases=[
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":info.clone()}]),Some(expected),"lounge_device_info","available"),
        (json!([{"type":"LOUNGE_SCREEN","name":"Living room","deviceInfo":info.clone()}]),Some("Living room"),"lounge_receiver","unobserved"),
        (json!([{"type":"LOUNGE_SCREEN","name":"One","deviceName":"Two","deviceInfo":info.clone()}]),None,"","unobserved"),
        (json!([{"type":"LOUNGE_SCREEN","name":"fixture-private-token","deviceInfo":info.clone()}]),None,"","unobserved"),
        (json!([{"type":"LOUNGE_SCREEN","screenId":"wrong","deviceInfo":info.clone()}]),None,"","unobserved"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":info.clone()},{"type":"LOUNGE_SCREEN","deviceInfo":info.clone()}]),None,"","unobserved"),
        (json!([{"type":"LOUNGE_SCREEN"},{"type":"REMOTE_CONTROL","deviceInfo":info.clone()}]),None,"","absent"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google"}}]),None,"","absent"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","model":"fixture-private-token"}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","id":"private-id","model":"private-id"}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","model":"https://example.invalid"}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","model":"bad\u{202e}name"}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","model":"m".repeat(101)}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","model":"sdk_0123456789abcdef0123456789abcdef"}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"brand":"google","model":"TV 123","other":"x".repeat(8192)}}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":"{invalid JSON"}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":r#"{"brand":"google","model":"One","model":"Two"}"#}]),None,"","rejected"),
        (json!([{"type":"LOUNGE_SCREEN","deviceInfo":{"screenId":"wrong","brand":"google","model":"TV 123"}}]),None,"","rejected"),
    ];
    for (i,(rows,want,source,status)) in cases.into_iter().enumerate() {
        s.apply(event(3+i as i64,rows),&mut p)?;
        let st=state.lock().unwrap();
        assert_eq!(st["reported_name"],json!(want),"case {i}");
        assert_eq!(st["reported_name_device_info_status"],status,"case {i}");
        if source.is_empty(){assert!(st["reported_name_source"].is_null(),"case {i}");}
        else{assert_eq!(st["reported_name_source"],source,"case {i}");}
    }
    s.apply(event(40,json!([{"type":"LOUNGE_SCREEN","deviceInfo":info}])),&mut p)?;
    assert_eq!(state.lock().unwrap()["reported_name"],expected);
    p.disconnect("offline");
    {
        let st=state.lock().unwrap();
        assert!(st["reported_name"].is_null());
        assert!(st["reported_name_device_info_fields"].is_null());
        assert_eq!(st["reported_name_device_info_status"],"unobserved");
    }
    p.reset();
    p.event("nowPlaying",&json!({"state":1}));
    assert!(state.lock().unwrap()["reported_name"].is_null());
    Ok(())
}
