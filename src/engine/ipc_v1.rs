// SPDX-License-Identifier: GPL-3.0-or-later
//! Additive, one-request local API. Legacy RPC retains its existing shape.
use super::{valid, normalize_connection, player, Device};
#[cfg(test)]
use super::{synchronize_audio_policy,synchronize_segment_policy};
use rustwrt_cast_core::identity;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use std::{collections::{HashMap, VecDeque}, fmt, time::{Duration, Instant}};
pub const MAX_REQUEST: usize = 8192;
pub const MAX_RESPONSE: usize = 262144;
const MAX_HISTORY: usize = 256;
const RETENTION: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub struct ApiError {
    code: &'static str,
    message: &'static str,
    retryable: bool,
}
impl ApiError {
    fn new(code: &'static str, message: &'static str, retryable: bool) -> Self { Self{code,message,retryable} }
    fn invalid() -> Self { Self::new("INVALID_ARGUMENT","Invalid request argument",false) }
    fn not_found() -> Self { Self::new("NOT_FOUND","Device or command not found",false) }
    fn internal() -> Self { Self::new("INTERNAL","Local operation failed",false) }
    fn limit() -> Self { Self::new("RESOURCE_LIMIT","Bounded command history is full",true) }
    // Permanent request/data limits are not a full transient replay or
    // command-history window. Keep the code and retryability distinct.
    #[cfg(test)]
    fn settings(e:super::settings::Error) -> Self {
        use super::settings::Error;
        match e {
            Error::Invalid=>Self::invalid(),
            Error::Conflict=>Self::new("CONFLICT","Settings changed; refresh before retrying",false),
            Error::Busy=>Self::new("BUSY","TV playback or audio change in progress",false),
            Error::NotFound=>Self::not_found(),
            Error::PolicySize=>Self::new("POLICY_SIZE_LIMIT","Saved settings exceed 4095 bytes",false),
            Error::ProfileLimit=>Self::new("PROFILE_LIMIT","Maximum 8 saved TV profiles",false),
            Error::RevisionExhausted=>Self::new("SETTINGS_REVISION_EXHAUSTED","Settings revision exhausted",false),
            Error::Storage=>Self::internal(),
        }
    }
}
type ApiResult = std::result::Result<Value,ApiError>;
pub fn failure(id: Value, code: &'static str, message: &'static str, retryable: bool) -> Value {
    json!({"v":1,"id":id,"ok":false,"error":{"code":code,"message":message,"retryable":retryable}})
}
fn reply(id:&str,r:ApiResult)->Value {
    match r { Ok(result)=>{let mut envelope=json!({"v":1,"id":id,"ok":true});envelope["result"]=result;envelope},
        Err(e)=>failure(json!(id),e.code,e.message,e.retryable) }
}
fn safe_id(s:&str,n:usize)->bool {
    !s.is_empty() && s.len()<=n && s.bytes().all(|b|b.is_ascii_alphanumeric()||b"_.:-".contains(&b))
}

// Reject duplicate fields recursively; do not let different parsers interpret
// the same id/method/params differently. Serde's normal nesting limit applies.
struct Strict(Value);
impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D:Deserializer<'de>>(d:D)->Result<Self,D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value=Strict;
            fn expecting(&self,f:&mut fmt::Formatter<'_>)->fmt::Result { f.write_str("JSON value without duplicate keys") }
            fn visit_bool<E:de::Error>(self,v:bool)->Result<Strict,E>{Ok(Strict(json!(v)))}
            fn visit_i64<E:de::Error>(self,v:i64)->Result<Strict,E>{Ok(Strict(json!(v)))}
            fn visit_u64<E:de::Error>(self,v:u64)->Result<Strict,E>{Ok(Strict(json!(v)))}
            fn visit_f64<E:de::Error>(self,v:f64)->Result<Strict,E>{Ok(Strict(json!(v)))}
            fn visit_str<E:de::Error>(self,v:&str)->Result<Strict,E>{Ok(Strict(json!(v)))}
            fn visit_string<E:de::Error>(self,v:String)->Result<Strict,E>{Ok(Strict(json!(v)))}
            fn visit_none<E:de::Error>(self)->Result<Strict,E>{Ok(Strict(Value::Null))}
            fn visit_unit<E:de::Error>(self)->Result<Strict,E>{Ok(Strict(Value::Null))}
            fn visit_seq<A:SeqAccess<'de>>(self,mut a:A)->Result<Strict,A::Error>{
                let mut out=Vec::new();while let Some(Strict(v))=a.next_element()?{out.push(v);}Ok(Strict(Value::Array(out)))
            }
            fn visit_map<A:MapAccess<'de>>(self,mut a:A)->Result<Strict,A::Error>{
                let mut out=Map::new();while let Some((k,Strict(v)))=a.next_entry::<String,Strict>()? {
                    if out.insert(k,v).is_some(){return Err(de::Error::custom("duplicate JSON field"));}
                }Ok(Strict(Value::Object(out)))
            }
        }
        d.deserialize_any(V)
    }
}
pub fn parse(bytes:&[u8])->Result<Value,serde_json::Error>{
    serde_json::from_slice::<Strict>(bytes).map(|v|v.0)
}
fn state_name(s:&Value)->&'static str {
    match s["command_status"].as_str(){Some("pending")=>if s["command_pending"]==true{"pending"}else{"unconfirmed"},Some("sent")=>"sent",
        Some("delivered")=>"delivered",Some("unconfirmed")=>"unconfirmed",Some("failed")=>"failed",
        _=>if s["command_pending"]==true{"pending"}else{"unconfirmed"}}
}
struct CommandRecord {id:String,device:String,state:&'static str,updated:Instant}
struct Replay {id:String,method:String,params:Value,response:Value,at:Instant}
// Per-process measurements only. CPU is one-core percent (can exceed 100).
// A first sample or unavailable counter is unknown, never fabricated zero.
#[derive(Default)]
struct ProcessResources { base: Option<(Instant,u64)>, percent: Option<f64> }
fn cpu_micros()->Option<u64>{
    let mut r=unsafe{std::mem::zeroed::<libc::rusage>()};
    if unsafe{libc::getrusage(libc::RUSAGE_SELF,&mut r)}!=0{return None;}
    let micros=|t:libc::timeval|->Option<u64>{let s=u64::try_from(t.tv_sec).ok()?;let u=u64::try_from(t.tv_usec).ok()?;if u>=1_000_000{return None;}s.checked_mul(1_000_000)?.checked_add(u)};
    micros(r.ru_utime)?.checked_add(micros(r.ru_stime)?)
}
fn rss_bytes(statm:&str,page:u64)->Option<u64>{
    if page==0{return None;}
    statm.split_ascii_whitespace().nth(1)?.parse::<u64>().ok()?.checked_mul(page)
}
impl ProcessResources {
    fn cpu_at(&mut self,now:Instant,cpu:Option<u64>)->Option<f64>{
        let Some(cpu)=cpu else{self.base=None;self.percent=None;return None;};
        if let Some((old_at,old_cpu))=self.base {
            let Some(elapsed)=now.checked_duration_since(old_at) else{self.base=Some((now,cpu));self.percent=None;return None;};
            if cpu<old_cpu{self.base=Some((now,cpu));self.percent=None;return None;}
            if elapsed<Duration::from_secs(1){return self.percent;}
            let value=(cpu-old_cpu) as f64/elapsed.as_secs_f64()/10_000.;
            self.percent=value.is_finite().then_some((value*10.).round()/10.);
        }
        self.base=Some((now,cpu));self.percent
    }
    fn snapshot(&mut self)->Value{
        let page=unsafe{libc::sysconf(libc::_SC_PAGESIZE)};
        let rss=u64::try_from(page).ok().and_then(|p|std::fs::read_to_string("/proc/self/statm").ok().and_then(|s|rss_bytes(&s,p)));
        json!({"cpu_percent":self.cpu_at(Instant::now(),cpu_micros()),"memory_rss_bytes":rss})
    }
}
pub struct Server {
    epoch:String,
    sequence:u64,
    active:HashMap<String,String>,
    commands:VecDeque<CommandRecord>,
    replay:VecDeque<Replay>,
    debug:HashMap<String,rustwrt_cast_core::survey_diag::Handle>,
    resources:ProcessResources,
    #[cfg(test)]
    profiles:Option<super::profile_runtime::Runtime>,
    managed:Option<super::managed_runtime::Managed>,
    #[cfg(test)]
    config_writes:bool,
    #[cfg(any(test, feature = "handoff-runtime"))]
    trial_gate: Option<std::sync::Arc<super::quiesce_trial::Coordinator>>,
}
impl Server {
    pub(super) fn disable_config_writes(&mut self){#[cfg(test)] {self.config_writes=false;}}
    pub(super) fn config_writes(&self)->bool{#[cfg(test)] {self.config_writes} #[cfg(not(test))] {false}}
    pub(super) fn attach_managed(&mut self,m:super::managed_runtime::Managed){self.managed=Some(m);}
    pub(super) fn managed_policy(&self,id:&str)->super::Result<Option<Value>>{match &self.managed{Some(m)=>m.policy(id).map(Some).map_err(|_|"Invalid runtime policy".into()),None=>Ok(None)}}
    pub(super) fn initialize_managed_state(&self,s:&mut Value){if let Some(m)=&self.managed{m.initialize_state(s)}}
    pub(super) fn applied_runtime(&self)->Option<Value>{self.managed.as_ref().map(|m|m.status())}
    fn managed_error(e:super::managed_runtime::Error)->ApiError{use super::managed_runtime::Error as E;let code=match e{E::Invalid=>"INVALID_ARGUMENT",E::Unavailable=>"UNAVAILABLE",E::Conflict=>"CONFLICT",E::Busy=>"BUSY",E::Restart=>"RESTART_REQUIRED",E::Exhausted=>"SETTINGS_REVISION_EXHAUSTED"};ApiError::new(code,"Effective runtime configuration not applied",false)}
    pub(super) fn resource_snapshot(&mut self)->Value{self.resources.snapshot()}
    pub(super) fn category_epoch(&self)->&str{&self.epoch}
    pub fn new()->super::Result<Self> {
        let mut bytes=[0u8;16];openssl::rand::rand_bytes(&mut bytes)?;
        Ok(Self::with_epoch(bytes.iter().map(|b|format!("{b:02x}")).collect()))
    }
    fn with_epoch(epoch:String)->Self {
        Self{epoch,sequence:0,active:HashMap::new(),commands:VecDeque::new(),replay:VecDeque::new(),debug:HashMap::new(),resources:Default::default(),#[cfg(test)] profiles:None,managed:None,#[cfg(test)] config_writes:true,
            #[cfg(any(test, feature = "handoff-runtime"))] trial_gate: None,
        }
    }
    #[cfg(any(test, feature = "handoff-runtime"))]
    pub(super) fn attach_trial_gate(&mut self, gate: std::sync::Arc<super::quiesce_trial::Coordinator>) {
        self.trial_gate = Some(gate);
    }
    #[cfg(any(test, feature = "handoff-runtime"))]
    pub(super) fn trial_mutation(&self) -> std::result::Result<Option<super::quiesce_trial::MutationLease>, ()> {
        match &self.trial_gate {
            Some(g) => g.mutation().map(Some).ok_or(()),
            None => Ok(None),
        }
    }
    pub(super) fn register_debug(&mut self,id:String,h:rustwrt_cast_core::survey_diag::Handle)->super::Result<()> {
        if !safe_id(&id,128)||self.debug.len()>=64||self.debug.contains_key(&id){return Err("invalid debug capture registry".into())}
        self.debug.insert(id,h);Ok(())
    }
    pub(super) fn debug_weak_handles(&self)->Vec<std::sync::Weak<std::sync::Mutex<rustwrt_cast_core::survey_diag::Capture>>> {
        self.debug.values().map(std::sync::Arc::downgrade).collect()
    }
    fn prune(&mut self) {
        let now=Instant::now();
        self.replay.retain(|r|now.duration_since(r.at)<RETENTION);
        self.commands.retain(|r|r.state=="pending"||now.duration_since(r.updated)<RETENTION);
        self.active.retain(|_,id|self.commands.iter().any(|r|r.id==*id));
    }
    pub fn observe(&mut self,s:&Value) {
        let Some(device)=s["id"].as_str() else{return};
        let Some(id)=self.active.get(device) else{return};
        if let Some(r)=self.commands.iter_mut().find(|r|r.id==*id) {
            let state=state_name(s);
            if state!=r.state && r.state=="pending" {r.state=state;r.updated=Instant::now();}
        }
    }
    // Called under the same state mutex before accepting a legacy command;
    // an old terminal v1 command cannot be mistaken for the next v0 result.
    pub fn clear_active(&mut self,s:&Value) {
        self.observe(s);
        if let Some(device)=s["id"].as_str(){self.active.remove(device);}
    }
    pub fn next_ticket(&mut self)->Option<String>{
        self.sequence=self.sequence.checked_add(1)?;
        Some(format!("{}:{}",self.epoch,self.sequence))
    }

    #[cfg(test)]
    pub(super) fn attach_profiles(&mut self,runtime:super::profile_runtime::Runtime){self.profiles=Some(runtime);}
    #[cfg(test)]
    pub(super) fn profiles_active(&self)->bool{self.profiles.is_some()}
    #[cfg(test)]
    pub(super) fn apply_profile_startup(&self,id:&str,policy:&mut Value)->super::Result<()>{
        if let Some(r)=&self.profiles{r.apply_startup(id,policy).map_err(|_|"invalid shared profile startup")?;}
        Ok(())
    }
    pub(super) fn add_profile_metadata(&self,value:&mut Value){
        #[cfg(not(test))] let _=value;
        #[cfg(test)]
        if let Some(rt)=&self.profiles {
            if let Some(id)=value["id"].as_str() {
                if let Ok(sel)=rt.public_selection(&self.epoch,id){
                    value["profile_id"]=sel["profile_id"].clone();
                    value["profile_revision"]=sel["revision"].clone();
                }
            }
        }
    }

    fn shared_settings_state(&self,s:&Value)->Value{
        let mut value=super::settings::state(s,&self.epoch);
        #[cfg(not(test))] {if let Some(o)=value.as_object_mut(){o.remove("presets");o.insert("profiles".into(),json!([]));}value["undo_available"]=json!(false);}
        #[cfg(test)]
        if let Some(rt)=&self.profiles{
            if let Some(o)=value.as_object_mut(){o.remove("presets");o.insert("profiles".into(),json!([]));}
            value["undo_available"]=json!(s["id"].as_str().is_some_and(|id|rt.custom_undo_available(id,s)));
        }
        value
    }
    #[cfg(test)]
    fn shared_custom_action(&mut self,devices:&[Device],id:&str,p:&Map<String,Value>)->ApiResult{
        use super::profile_runtime::Outcome;
        keys(p,&["id","revision","action"])?;
        let local=self.profile_revision(p.get("revision").ok_or_else(ApiError::invalid)?)?;
        let action=p.get("action").and_then(Value::as_str).ok_or_else(ApiError::invalid)?;
        let rt=self.profiles.as_mut().ok_or_else(ApiError::internal)?;
        let expected=rt.revision();
        let result=match action{
            "undo"=>rt.undo_custom(id,expected,local,devices),
            "reset"=>rt.reset_custom(id,expected,local,devices),
            _=>return Err(ApiError::new("UNSUPPORTED","Use shared Profiles",false)),
        }.map_err(Self::profile_error)?;
        let changed=match result{
            Outcome::Unchanged{..}=>false,Outcome::Committed{..}=>true,
            Outcome::CommittedUnconfirmed{..}=>return Err(ApiError::new("UNCONFIRMED","Profile durability unconfirmed; refresh",false)),
        };
        for d in devices{
            let s=d.state.lock().map_err(|_|ApiError::new("UNCONFIRMED","TV settings unavailable; refresh",false))?;
            if s["id"]==id{return Ok(json!({"changed":changed,"settings":self.shared_settings_state(&s),"policies":policies(&s)}))}
        }
        Err(ApiError::new("UNCONFIRMED","TV settings unavailable; refresh",false))
    }

    #[cfg(test)]
    fn profile_error(error:super::profile_runtime::Error)->ApiError{
        use super::{profile_runtime::Error as E,profile_registry::Error as R,profile_storage::Error as S,profile_projection::ProjectionError as P};
        let code=match error {
            E::Registry(R::Conflict|R::DuplicateId)|E::Storage(S::Conflict)|E::Projection(P::Conflict)|E::DeviceConflict=>"CONFLICT",
            E::Registry(R::DuplicateName)=>"DUPLICATE_NAME",
            E::Registry(R::InvalidId|R::InvalidName|R::InvalidPolicy)=>"INVALID_ARGUMENT",
            E::Registry(R::NotFound)|E::NotActive=>"NOT_FOUND",
            E::Registry(R::ProfileInUse)=>"PROFILE_IN_USE",
            E::Registry(R::ProfileManaged)=>"PROFILE_MANAGED",
            E::Registry(R::ProfileLimit)=>"PROFILE_LIMIT",
            E::Registry(R::TvLimit)=>"TV_LIMIT",
            E::Registry(R::PolicySizeLimit)=>"POLICY_SIZE_LIMIT",
            E::Registry(R::RegistrySizeLimit)|E::Storage(S::TooLarge)=>"REGISTRY_SIZE_LIMIT",
            E::Storage(S::MissingInitializedRegistry)=>"PROFILE_REGISTRY_MISSING",
            E::Registry(R::RevisionExhausted)|E::Projection(P::RevisionExhausted)=>"SETTINGS_REVISION_EXHAUSTED",
            E::Projection(P::Busy)=>"BUSY",
            E::LifecycleRequired=>"UNSUPPORTED",
            _=>"INTERNAL",
        };
        ApiError::new(code,"Shared profile operation not confirmed",false)
    }
    #[cfg(test)]
    fn profile_revision(&self,token:&Value)->Result<u64,ApiError>{
        let raw=token.as_str().ok_or_else(ApiError::invalid)?;
        let (epoch,rev)=raw.split_once(':').ok_or_else(ApiError::invalid)?;
        let n=rev.parse::<u64>().map_err(|_|ApiError::invalid())?;
        if rev!=n.to_string(){return Err(ApiError::invalid())}
        if epoch!=self.epoch{return Err(ApiError::new("CONFLICT","Profiles changed",false))}
        Ok(n)
    }
    #[cfg(test)]
    fn current_public_policy(devices:&[Device],id:&str)->ApiResult{
        for d in devices{
            let s=d.state.lock().map_err(|_|ApiError::internal())?;
            if s["id"]==id{return Ok(policies(&s))}
        }
        Err(ApiError::not_found())
    }
    #[cfg(test)]
    fn profiles_call(&mut self,devices:&[Device],method:&str,p:&Map<String,Value>)->ApiResult{
        use super::{profile_registry::Operation,profile_runtime::Outcome};
        if self.profiles.is_none(){return Err(ApiError::new("UNSUPPORTED","Shared profiles unavailable",false))}
        if method=="profiles.list"{
            keys(p,&[])?;return Ok(self.profiles.as_ref().unwrap().public_list(&self.epoch));
        }
        if method=="profiles.get"{
            keys(p,&["id"])?;
            let id=p.get("id").and_then(Value::as_str).ok_or_else(ApiError::invalid)?;
            return self.profiles.as_ref().unwrap().public_get(&self.epoch,id).map_err(Self::profile_error);
        }
        let expected=self.profile_revision(p.get("revision").ok_or_else(ApiError::invalid)?)?;
        let strv=|k:&str|p.get(k).and_then(Value::as_str).map(str::to_owned).ok_or_else(ApiError::invalid);
        let (op,status,tv)=match method{
            "profiles.create"=>{
                keys(p,&["revision","name","policy"])?;
                let mut bytes=[0u8;16];openssl::rand::rand_bytes(&mut bytes).map_err(|_|ApiError::internal())?;
                (Operation::Create{id:bytes.iter().map(|b|format!("{b:02x}")).collect(),name:strv("name")?,policy:p["policy"].clone()},"created",None)
            }
            "profiles.update"=>{keys(p,&["revision","id","name","policy"])?;(Operation::Update{id:strv("id")?,name:strv("name")?,policy:p["policy"].clone()},"updated",None)}
            "profiles.delete"=>{keys(p,&["revision","id"])?;(Operation::Delete{id:strv("id")?},"deleted",None)}
            "profiles.assign"=>{
                keys(p,&["revision","tv_id","profile_id"])?;
                let tv=strv("tv_id")?;let selected=match p.get("profile_id"){Some(Value::Null)=>None,Some(Value::String(x))=>Some(x.clone()),_=>return Err(ApiError::invalid())};
                (Operation::Assign{tv:tv.clone(),profile:selected},"assigned",Some(tv))
            }
            _=>return Err(ApiError::new("UNSUPPORTED","Unknown shared profile operation",false)),
        };
        let rt=self.profiles.as_mut().unwrap();
        let outcome=rt.apply(op,expected,devices).map_err(Self::profile_error)?;
        let status=match outcome{Outcome::Unchanged{..}=>"unchanged",Outcome::Committed{..}=>status,Outcome::CommittedUnconfirmed{..}=>return Err(ApiError::new("UNCONFIRMED","Profile durability unconfirmed; refresh",false))};
        let mut result=json!({"status":status,"revision":rt.revision_token(&self.epoch)});
        if let Some(id)=tv{
            let sel=rt.public_selection(&self.epoch,&id).map_err(Self::profile_error)?;
            result["profile_id"]=sel["profile_id"].clone();
            result["policies"]=Self::current_public_policy(devices,&id).map_err(|_|ApiError::new("UNCONFIRMED","Profile state unavailable; refresh",false))?;
        }
        Ok(result)
    }
    // Shared registry is the only authority for profile-owned behavior and
    // per-TV statistics consent; legacy policy sidecar APIs cannot bypass it.
    #[cfg(test)]
    fn shared_policy_value(&mut self,devices:&[Device],id:&str,key:&str,value:&str)->ApiResult{
        use super::{profile_registry::Operation,profile_runtime::Outcome,profile_policy,profile_projection::BEHAVIOR_KEYS,segment_modes::{self,Mode,Plan}};
        let rt=self.profiles.as_mut().ok_or_else(ApiError::internal)?;
        let tv=rt.registry().tv(id).ok_or_else(ApiError::not_found)?;
        let expected=rt.revision();
        let op=if key=="statistics"{
            if !matches!(value,"0"|"1"){return Err(ApiError::invalid())}
            Operation::SetStatistics{tv:id.to_owned(),enabled:value=="1"}
        }else{
            if tv.selected().is_some(){return Err(ApiError::new("PROFILE_MANAGED","Settings managed by shared profile",false))}
            let mut next=profile_policy::with_mirrors(rt.effective(id).ok_or_else(ApiError::not_found)?).ok_or_else(ApiError::internal)?;
            if key=="segment_category_delta"{
                let fields=value.split(':').collect::<Vec<_>>();
                if fields.len()!=4||value.len()>96||!segment_modes::CATEGORIES.contains(&fields[1]){return Err(ApiError::invalid())}
                if fields[0]!=self.epoch||next["skip_sponsorblock"]!="1"{return Err(ApiError::new("CONFLICT","Category settings changed",false))}
                let from=Mode::parse(fields[2]).ok_or_else(ApiError::invalid)?;
                let to=Mode::parse(fields[3]).ok_or_else(ApiError::invalid)?;
                let mut plan=next[segment_modes::KEY].as_str().and_then(Plan::parse).ok_or_else(ApiError::internal)?;
                if plan.mode(fields[1])!=from && plan.mode(fields[1])!=to{return Err(ApiError::new("CONFLICT","Category settings changed",false))}
                plan.set_mode(fields[1],to).ok_or_else(ApiError::invalid)?;plan.write(&mut next);
            }else{
                if !BEHAVIOR_KEYS.contains(&key)&&!matches!(key,"mute_ads"|"skip_categories"){return Err(ApiError::invalid())}
                if !valid(key,value){return Err(ApiError::invalid())}
                next[key]=json!(value);
                synchronize_audio_policy(&mut next,key,value);
                synchronize_segment_policy(&mut next,key,value);
            }
            let policy=profile_policy::from_effective(&next).ok_or_else(ApiError::invalid)?;
            Operation::SetCustom{tv:id.to_owned(),policy}
        };
        let changed=match rt.apply(op,expected,devices).map_err(Self::profile_error)?{
            Outcome::Unchanged{..}=>false,Outcome::Committed{..}=>true,
            Outcome::CommittedUnconfirmed{..}=>return Err(ApiError::new("UNCONFIRMED","Profile durability unconfirmed; refresh",false))
        };
        let policies=Self::current_public_policy(devices,id).map_err(|_|ApiError::new("UNCONFIRMED","Profile state unavailable; refresh",false))?;
        Ok(json!({"saved":true,"changed":changed,"policies":policies}))
    }
    #[cfg(test)]
    pub(super) fn legacy_shared_policy(&mut self,devices:&[Device],req:&Value)->Option<Value>{
        self.profiles.as_ref()?;
        let id=req["id"].as_str()?;
        let key=req["key"].as_str()?;
        let value=req["value"].as_str()?;
        Some(match self.shared_policy_value(devices,id,key,value){
            Ok(r)=>r,
            Err(e)=>{let current=Self::current_public_policy(devices,id).unwrap_or(Value::Null);json!({"saved":false,"error_code":e.code,"policies":current})}
        })
    }

    fn enabled(&self,method:&str)->bool {identity::ENGINE_METHODS.contains(&method)}
    fn debug_manual_admission(&self,p:&Map<String,Value>,phase:&str,reason:Option<&str>){
        let Some(action)=p.get("action").and_then(Value::as_str).and_then(rustwrt_cast_core::survey_diag::manual_action) else{return};
        let Some(h)=p.get("id").and_then(Value::as_str).and_then(|id|self.debug.get(id)) else{return};
        // This runs outside call(), after its state guard has dropped; never
        // reverse the diagnostic->state lock ordering in debug_snapshot().
        if let Ok(mut c)=h.lock(){c.manual_control(action,phase,reason,None);}
    }
    pub fn dispatch(&mut self,devices:&[Device],req:Value)->Value {
        if req["method"]!="policy.preview"{self.prune();}
        let fallback=req["id"].as_str().filter(|s|safe_id(s,64)).map(str::to_owned);
        if req["v"]!=1 {
            return failure(json!(fallback),"VERSION","Unsupported protocol version",false);
        }
        let Some(id)=fallback else{return failure(Value::Null,"INVALID_ARGUMENT","Invalid request id",false)};
        let Some(obj)=req.as_object() else{return reply(&id,Err(ApiError::invalid()))};
        if obj.len()!=4 || !["v","id","method","params"].iter().all(|k|obj.contains_key(*k)) {
            return reply(&id,Err(ApiError::invalid()));
        }
        let Some(method)=req["method"].as_str() else{return reply(&id,Err(ApiError::invalid()))};
        let Some(params)=req["params"].as_object() else{return reply(&id,Err(ApiError::invalid()))};
        if !self.enabled(method){return reply(&id,Err(ApiError::new("UNSUPPORTED","Method not implemented",false)))}
        if !self.config_writes()&&(method.starts_with("profiles.")||matches!(method,"policy.set"|"settings.mutate"|"handoff.apply")){return reply(&id,Err(ApiError::new("BACKEND_MANAGED","Configuration managed by Backend",false)))}
        // Only mutating requests need replay retention. Never evict live
        // mutation records to make room; reject new ones when the window is full.
        // Read-only requests use unique IDs but need not cache changing state.
        if let Some(old)=self.replay.iter().find(|r|r.id==id) {
            return if old.method==method && old.params==req["params"] {old.response.clone()}
                else {reply(&id,Err(ApiError::new("CONFLICT","Request id already used",false)))};
        }
        let mutation=matches!(method,"policy.set"|"playback.control"|"debug.events.start"|"debug.events.stop"|"snooze.set"|"settings.mutate"|"profiles.create"|"profiles.update"|"profiles.delete"|"profiles.assign"|"runtime.config.apply");
        if method=="playback.control"{self.debug_manual_admission(params,"requested",None);}
        if mutation && self.replay.len()>=MAX_HISTORY {
            if method=="playback.control"{self.debug_manual_admission(params,"rejected",Some("RESOURCE_LIMIT"));}
            return reply(&id,Err(ApiError::limit()))
        }
        // Test-only guard: replay hits above are read-only, but every NEW
        // mutation must hold admission through call and replay bookkeeping.
        #[cfg(any(test, feature = "handoff-runtime"))]
        let _trial_mutation = if mutation {
            match self.trial_mutation() {
                Ok(lease) => lease,
                Err(()) => {
                    if method=="playback.control"{self.debug_manual_admission(params,"rejected",Some("BUSY"));}
                    return reply(&id,Err(ApiError::new("BUSY","Upgrade preparation in progress",false)))
                },
            }
        } else { None };
        let result=self.call(devices,method,params);
        if method=="playback.control"{
            match &result{Ok(_)=>self.debug_manual_admission(params,"accepted",None),Err(e)=>self.debug_manual_admission(params,"rejected",Some(e.code))}
        }
        let response=reply(&id,result);
        if mutation {self.replay.push_back(Replay{id,method:method.into(),params:req["params"].clone(),response:response.clone(),at:Instant::now()});}
        response
    }
    fn call(&mut self,devices:&[Device],method:&str,p:&Map<String,Value>)->ApiResult {
        if matches!(method,"runtime.config.status"|"runtime.config.apply"){
            let m=self.managed.as_mut().ok_or_else(||ApiError::new("UNSUPPORTED","Managed runtime unavailable",false))?;
            if method=="runtime.config.status"{keys(p,&[])?;return Ok(m.status())}
            keys(p,&["expected_revision","expected_digest","revision","digest"])?;
            let get=|k:&str|p.get(k).and_then(Value::as_str).ok_or_else(ApiError::invalid);
            return m.apply(devices,get("expected_revision")?,get("expected_digest")?,get("revision")?,get("digest")?).map_err(Self::managed_error)
        }
        if !self.config_writes()&&(method.starts_with("profiles.")||matches!(method,"policy.set"|"settings.mutate"|"handoff.apply")){return Err(ApiError::new("BACKEND_MANAGED","Configuration managed by Backend",false))}
        #[cfg(test)]
        if method.starts_with("profiles."){return self.profiles_call(devices,method,p)}
        if matches!(method,"health"|"status"|"device.list") {
            if !p.is_empty(){return Err(ApiError::invalid())}
            if method=="health" {
                let resources=self.resource_snapshot();
                #[cfg(any(test, feature = "handoff-runtime"))]
                let hint=self.trial_gate.as_ref().map(|g|json!(g.ready_hint())).unwrap_or(Value::Null);
                #[cfg(not(any(test, feature = "handoff-runtime")))]
                let hint=Value::Null;
                let result=json!({"handoff_ready_hint":hint,"resources":resources,"prefetch_video_metadata_active":false,"service":"running","epoch":self.epoch,"pid":std::process::id(),"core":identity::engine_info(),"limits":{"request_bytes":MAX_REQUEST,"response_bytes":MAX_RESPONSE,"replay_seconds":RETENTION.as_secs(),"history_entries":MAX_HISTORY,"debug_window_seconds":60,"debug_max_events":256,"debug_retained_events":32}});
                return Ok(result);
            } else {
            let mut snapshots=Vec::with_capacity(devices.len());
            for d in devices {let s=d.state.lock().map_err(|_|ApiError::internal())?;self.observe(&s);snapshots.push(self.snapshot(&s));}
            let mut result=json!({"resources":self.resource_snapshot()});result["devices"]=Value::Array(snapshots);if let Some(proof)=self.applied_runtime(){result["runtime_config"]=proof;}
            return Ok(result);
            }
        }
        let device=p.get("id").and_then(Value::as_str).filter(|s|safe_id(s,128)).ok_or_else(ApiError::invalid)?;
        if matches!(method,"debug.events.start"|"debug.events.read"|"debug.events.stop") {
            use rustwrt_cast_core::survey_diag::CaptureError;
            keys(p,&["id"])?;
            let h=self.debug.get(device).ok_or_else(ApiError::not_found)?;
            let mut c=h.lock().map_err(|_|ApiError::internal())?;
            return match method {
                "debug.events.start"=>c.start().map_err(|e|match e{
                    CaptureError::Busy=>ApiError::new("BUSY","Capture already open",true),
                    CaptureError::Internal=>ApiError::internal()}),
                "debug.events.read"=>Ok(c.read()),
                _=>Ok(c.stop()),
            };
        }
        #[cfg(test)]
        if method=="policy.set"&&self.profiles_active(){
            keys(p,&["id","key","value"])?;let key=p.get("key").and_then(Value::as_str).ok_or_else(ApiError::invalid)?;
            let val=policy_value(key,p.get("value").ok_or_else(ApiError::invalid)?)?;
            return self.shared_policy_value(devices,device,key,&val);
        }
        #[cfg(test)]
        if method=="settings.mutate"&&self.profiles_active(){return self.shared_custom_action(devices,device,p)}
        let mut found=None;
        for d in devices {
            let s=d.state.lock().map_err(|_|ApiError::internal())?;
            if s["id"]==device {found=Some((d,s));break;}
        }
        let (d,mut s)=found.ok_or_else(ApiError::not_found)?;
        if method=="policy.preview"{keys(p,&["id"])?;return Ok(super::policy_preview::snapshot(&s));}
        self.observe(&s);
        match method {
            "device.show"=>{keys(p,&["id"])?;Ok(json!({"device":self.snapshot(&s)}))}
            "observability.get"=>{keys(p,&["id"])?;Ok(json!({"summary":s["observability_summary"],"history":s["_observability_history"]}))}
            "channel.source"=>{
                keys(p,&["id"])?;
                super::current_channel::source(&s,&self.epoch)
                    .ok_or_else(||ApiError::new("CONFLICT","Confirmed current video unavailable",false))
            }
            "policy.get"=>{keys(p,&["id"])?;Ok(json!({"policies":policies(&s)}))}
            #[cfg(test)]
            "policy.set"=>{
                keys(p,&["id","key","value"])?;
                let key=p.get("key").and_then(Value::as_str).ok_or_else(ApiError::invalid)?;
                let val=policy_value(key,p.get("value").ok_or_else(ApiError::invalid)?)?;
                let mut next=s["policy_overrides"].clone();
                if !next.is_object(){return Err(ApiError::internal())}
                next[key]=json!(&val);
                synchronize_audio_policy(&mut next,key,&val);
                synchronize_segment_policy(&mut next,key,&val);
                super::settings::commit(&mut s,&d.policy,next,true).map_err(ApiError::settings)?;
                Ok(json!({"saved":true,"policies":policies(&s)}))
            }
            "settings.get"=>{keys(p,&["id"])?;Ok(self.shared_settings_state(&s))}
            #[cfg(test)]
            "settings.mutate"=>{
                let changed=super::settings::mutate(&mut s,&d.policy,&self.epoch,p).map_err(ApiError::settings)?;
                Ok(json!({"changed":changed,"settings":self.shared_settings_state(&s),"policies":policies(&s)}))
            }
            "snooze.set"=>{
                keys(p,&["id","mode"])?;
                let mode=p.get("mode").and_then(Value::as_str).ok_or_else(ApiError::invalid)?;
                let state=super::snooze::set(&mut s,mode).map_err(|_|ApiError::invalid())?;
                Ok(json!({"snooze":state}))
            }
            "playback.control"=>{
                if !p.contains_key("action")||p.keys().any(|k|!["id","action","value","text"].contains(&k.as_str())){return Err(ApiError::invalid())}
                let action=p["action"].as_str().filter(|a|safe_id(a,32)).ok_or_else(ApiError::invalid)?;
                validate_action(action,p)?;
                if s["connection"]!="connected"{return Err(ApiError::new("OFFLINE","Device not connected",true))}
                if s["policy_overrides"]["controller_mode"]=="passive"{return Err(ApiError::new("PERMISSION_DENIED","Controller is passive",false))}
                if s["command_pending"]==true{return Err(ApiError::new("BUSY","Device command pending",true))}
                if self.commands.len()>=MAX_HISTORY{return Err(ApiError::limit())}
                let mut request=json!({"method":"control","id":device,"action":action});
                if let Some(v)=p.get("value"){request["value"]=v.clone();}
                if let Some(t)=p.get("text"){request["text"]=t.clone();}
                // Existing command validation/semantics stay authoritative.
                let validated=player::command(&s,&request).map_err(|_|ApiError::new("CONFLICT","Playback command unavailable in current device state",false))?;
                if action=="skip_segment"{
                    request["_segment_target"]=json!([s["video_id"],validated.1["newTime"]]);
                }
                let command_id=self.next_ticket().ok_or_else(ApiError::limit)?;
                request["_command_ticket"]=json!(command_id);
                d.tx.try_send(request).map_err(|_|ApiError::new("BUSY","Device command unavailable",true))?;
                self.clear_active(&s);
                s["_command_ticket"]=json!(command_id);
                self.active.insert(device.into(),command_id.clone());
                self.commands.push_back(CommandRecord{id:command_id.clone(),device:device.into(),state:"pending",updated:Instant::now()});
                s["command_confirm_ms"]=Value::Null;
                if matches!(action,"seek"|"back10"|"forward10"|"skip_segment"){s["seek_confirm_ms"]=Value::Null;}
                s["command_action"]=json!(action);s["command_status"]=json!("pending");s["command_pending"]=json!(true);
                if let Some(o)=s.as_object_mut(){o.remove("buffered_fraction");}
                Ok(json!({"accepted":true,"command_id":command_id}))
            }
            "command.status"=>{
                keys(p,&["id","command_id"])?;
                let id=p["command_id"].as_str().filter(|s|safe_id(s,80)).ok_or_else(ApiError::invalid)?;
                let r=self.commands.iter().find(|r|r.device==device&&r.id==id).ok_or_else(ApiError::not_found)?;
                Ok(json!({"command_id":r.id,"state":r.state}))
            }
            _=>Err(ApiError::new("UNSUPPORTED","Method not implemented",false))
        }
    }
    fn snapshot(&self,s:&Value)->Value {
        let mut out=public_snapshot_fields(s);
        out.insert("policy_overrides".into(),policies(s));
        #[cfg(test)]
        if let Some(rt)=&self.profiles{if let Some(id)=s["id"].as_str(){if let Ok(sel)=rt.public_selection(&self.epoch,id){out.insert("profile_id".into(),sel["profile_id"].clone());out.insert("profile_revision".into(),sel["revision"].clone());}}}
        out.insert("snooze".into(),super::snooze::status(s));
        out.insert("current_channel_ready".into(),json!(super::current_channel::ready(s)));
        if let Some(rows)=s["controllers"].as_array(){
            out.insert("controllers".into(),json!(rows.iter().take(32).map(|row|{
                let name=row["name"].as_str().filter(|n|!n.is_empty()&&n.len()<=128&&!n.chars().any(char::is_control));
                let is_self=row["self"]==true;
                let mut out=json!({"name":name,"self":is_self});
                if !is_self{
                    if let Some(kind @ ("mobile"|"desktop"|"web"))=row["client_kind"].as_str(){out["client_kind"]=json!(kind);}
                }
                out
            }).collect::<Vec<_>>()));
        }
        for key in ["segment_stats","lifetime_stats"]{
            if let Some(v)=s.get(key){
                if v.is_null(){out.insert(key.into(),Value::Null);}else{
                    let mut stats=Map::new();for k in ["skips","ad_skips","ad_mutes","seconds","ad_seconds","total_seconds"]{
                        if let Some(n)=v.get(k).filter(|n|n.is_number()){stats.insert(k.into(),n.clone());}
                    }out.insert(key.into(),Value::Object(stats));
                }
            }
        }
        if let Some(v)=s.get("period_stats"){out.insert("period_stats".into(),super::statistics::public_periods(v));}
        if let Some(a)=s["segments"].as_array(){
            out.insert("segments".into(),Value::Array(a.iter().take(1024).map(|seg|{let mut row=json!({"start":seg["start"],"end":seg["end"]}); if seg["mode"]=="mark"{row["mode"]=json!("mark");} row}).collect()));
        }
        out.insert("command_id".into(),s["id"].as_str().and_then(|id|self.active.get(id)).map(|id|json!(id)).unwrap_or(Value::Null));
        let mut snapshot=Value::Object(out);
        super::settings::redact_disabled_statistics(&mut snapshot);
        snapshot
    }
}
// Keep a sorted allowlist for the v1 snapshot. Normalization uses the same
// public fields as before, but private/state-only data need not be cloned.
const PUBLIC_SNAPSHOT_FIELDS:&[&str]=&[
    "ad_active","ad_can_skip","ad_dispatch_ms","ad_duration","ad_first_event","ad_mute_attempts",
    "ad_mute_blocked_count","ad_mute_eligible_ms","ad_mute_ms","ad_mute_reason","ad_playback_age_ms","ad_position",
    "ad_restore_ms","ad_skip_at","ad_skip_confirm_ms","ad_skip_dispatch_ms","ad_skip_estimated","ad_skip_in",
    "ad_skip_pending","ad_skippable","ad_volume_age_ms","audio_recovery_status","author","auto_mute_confirm_ms","auto_mute_confirm_scope",
    "auto_seek_pending","autoplay","buffered_fraction","command_action","command_confirm_ms","command_pending","command_status",
    "config_section","connection","connection_reason","controller_count","debug_capture_offline_supported","duration",
    "has_next","has_previous","id","last_reported_name","last_reported_name_source","mute_known","muted","name",
    "observability_summary","playback","policy_ready","position","position_known","quality","queue","queue_complete","reported_name",
    "reported_name_auth_fields","reported_name_availability_fields","reported_name_device_info_fields",
    "reported_name_device_info_status","reported_name_fields","reported_name_source","reported_name_status",
    "retry_count","retry_in_ms","seek_confirm_ms","seek_end","seek_start","segment_fetch_ms","segment_fetch_status",
    "speed","title","title_fetch_ms","title_fetch_status","title_queue_ms","title_ready_ms","undo_segment_available","up_next","video_id","volume",
];
fn public_snapshot_fields(s:&Value)->Map<String,Value>{
    let mut out=Map::new();
    // Sparse snapshots are cheaper to traverse directly; dense ones
    // avoid repeated allowlist binary searches before normalization.
    if let Some(fields)=s.as_object().filter(|fields|fields.len()<=32){
        for (k,v) in fields {
            if PUBLIC_SNAPSHOT_FIELDS.binary_search(&k.as_str()).is_ok(){out.insert(k.clone(),v.clone());}
        }
    }else{
        for &k in PUBLIC_SNAPSHOT_FIELDS {if let Some(v)=s.get(k){out.insert(k.into(),v.clone());}}
    }
    let mut normalized=Value::Object(out);
    normalize_connection(&mut normalized);
    let Value::Object(mut out)=normalized else{unreachable!()};
    // Future legacy normalization must never add fields outside v1.
    out.retain(|k,_|PUBLIC_SNAPSHOT_FIELDS.binary_search(&k.as_str()).is_ok());
    out
}
fn validate_action(action:&str,p:&Map<String,Value>)->Result<(),ApiError>{
    let v=p.get("value");let t=p.get("text");
    let n=v.and_then(Value::as_i64);
    let video=t.and_then(Value::as_str).is_some_and(|s|s.len()==11&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b)));
    let ok=match action{
        "play"|"pause"|"next"|"previous"|"back10"|"forward10"|"skip_ad"|"undo_segment"=>v.is_none()&&t.is_none(),
        "volume"=>t.is_none()&&n.is_some_and(|n|(0..=100).contains(&n)),
        "mute"=>t.is_none()&&matches!(n,Some(0|1)),
        "seek"=>t.is_none()&&n.is_some_and(|n|(0..=604800).contains(&n)),
        "skip_segment"=>t.is_none()&&n.is_some_and(|n|(0..=1023).contains(&n)),
        "dpad"=>v.is_none()&&t.and_then(Value::as_str).is_some_and(|s|matches!(s,"LEFT"|"RIGHT"|"ENTER"|"UP"|"DOWN"|"BACK")),
        "play_video"|"queue_add"|"queue_next"|"queue_remove"=>v.is_none()&&video,
        "queue_move"=>matches!(n,Some(-1|1))&&video,
        _=>false,
    };
    if ok{Ok(())}else{Err(ApiError::invalid())}
}
fn keys(p:&Map<String,Value>,required:&[&str])->Result<(),ApiError>{
    if p.len()!=required.len()||!required.iter().all(|k|p.contains_key(*k)){Err(ApiError::invalid())}else{Ok(())}
}
fn policies(s:&Value)->Value {
    let mut out=Map::new();
    if let Some(p)=s["policy_overrides"].as_object(){for (k,v) in p {if let Some(t)=v.as_str(){if valid(k,t){out.insert(k.clone(),v.clone());}}}}
    Value::Object(out)
}
#[cfg(test)]
fn policy_value(k:&str,v:&Value)->Result<String,ApiError>{
    let value=match k{
        "statistics"|"auto_play"|"mute_ads"|"skip_ads"|"skip_sponsorblock"|"early_audio_restore"=>v.as_bool().map(|b|if b{"1".into()}else{"0".into()}),
        "minimum_skip_length"=>v.as_u64().map(|n|n.to_string()),
        super::segment_modes::KEY=>super::segment_modes::Plan::typed(v).map(|p|p.encode()),
        "controller_mode"|"auto_mute_mode"=>v.as_str().map(str::to_owned),
        "skip_categories"=>if v=="none"{Some("none".into())}else{
            v.as_array().filter(|a|a.len()<=16).and_then(|a|a.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                .filter(|a|a.iter().enumerate().all(|(i,c)|!a[..i].contains(c) && !c.contains(',') && *c!="none")).map(|a|if a.is_empty(){"none".into()}else{a.join(",")})},
        _=>None,
    }.ok_or_else(ApiError::invalid)?;
    if !valid(k,&value){return Err(ApiError::invalid())}Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf,sync::{Arc,Mutex,mpsc}};
    fn fixture()->(Device,mpsc::Receiver<Value>){
        let (tx,rx)=mpsc::sync_channel(1);
        let d=Device{state:Arc::new(Mutex::new(json!({"id":"dev","connection":"connected","has_next":true,"policy_overrides":{"controller_mode":"standard","skip_ads":"1"},"access_token":"secret","screen_id":"hidden"}))),tx,policy:PathBuf::new()};
        (d,rx)
    }
    fn request(id:&str,method:&str,params:Value)->Value{json!({"v":1,"id":id,"method":method,"params":params})}
    #[test]
    fn consent_off_redacts_cached_statistics_immediately_without_worker_refresh(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        {
            let mut s=devices[0].state.lock().unwrap();
            // Mimic the state immediately after a durable consent mutation,
            // before any Player refresh (including rapid Off -> On).
            s["policy_overrides"]["statistics"]=json!("0");
            s["segment_stats"]=json!({"ad_mutes":3});
            s["lifetime_stats"]=json!({"ad_mutes":7});
            let row=json!({"start_day":20816,"end_day":20816,"partial":false,
                "skips":1,"ad_skips":0,"ad_mutes":2,"seconds":1.0,"ad_seconds":0.0,"total_seconds":1.0});
            s["period_stats"]=json!({"basis":"utc","day":row.clone(),"week":row.clone(),"month":row});
        }
        let before=devices[0].state.lock().unwrap().clone();
        let status=srv.dispatch(&devices,request("off-status","status",json!({})));
        let show=srv.dispatch(&devices,request("off-show","device.show",json!({"id":"dev"})));
        let legacy=super::super::rpc(&devices,json!({"method":"status"}),&mut srv).unwrap();
        let views=[&status["result"]["devices"][0],&show["result"]["device"],&legacy["devices"][0]];
        for view in views{
            assert_eq!(view["policy_overrides"]["statistics"],"0");
            for key in ["segment_stats","lifetime_stats","period_stats"]{
                assert_eq!(view.get(key),Some(&Value::Null),"{key}");
            }
        }
        assert_eq!(*devices[0].state.lock().unwrap(),before);
        assert!(rx.try_recv().is_err());
        // No worker tick: re-enabling must still see retained counters.
        devices[0].state.lock().unwrap()["policy_overrides"]["statistics"]=json!("1");
        let status=srv.dispatch(&devices,request("on-status","status",json!({})));
        let legacy=super::super::rpc(&devices,json!({"method":"status"}),&mut srv).unwrap();
        for view in [&status["result"]["devices"][0],&legacy["devices"][0]]{
            assert_eq!(view["segment_stats"]["ad_mutes"],3);
            assert_eq!(view["lifetime_stats"]["ad_mutes"],7);
            assert_eq!(view["period_stats"]["day"]["ad_mutes"],2);
        }
        assert_eq!(devices[0].state.lock().unwrap()["period_stats"],before["period_stats"]);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn current_channel_is_local_read_only_and_generation_bound(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
        {let mut s=devices[0].state.lock().unwrap();s["video_id"]=json!("video123456");s["playback"]=json!(1);s["ad_active"]=json!(false);s["position_known"]=json!(true);s["command_pending"]=json!(false);
         crate::current_channel::invalidate(&mut s);crate::current_channel::confirm(&mut s);}
        let result=srv.dispatch(&devices,request("c1","channel.source",json!({"id":"dev"})));
        assert_eq!(result["result"]["video_id"],"video123456");assert_eq!(result["result"]["context"],"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:1");
        assert_eq!(srv.dispatch(&devices,request("c2","channel.source",json!({"id":"dev","video_id":"other123456"})))["error"]["code"],"INVALID_ARGUMENT");
        let snap=srv.dispatch(&devices,request("c3","status",json!({})));assert_eq!(snap["result"]["devices"][0]["current_channel_ready"],true);assert!(!snap.to_string().contains("_current_channel"));
        {let mut s=devices[0].state.lock().unwrap();crate::current_channel::invalidate(&mut s);}
        assert_eq!(srv.dispatch(&devices,request("c4","channel.source",json!({"id":"dev"})))["error"]["code"],"CONFLICT");assert!(rx.try_recv().is_err());
    }
    #[test]
    fn removed_dry_run_rpc_is_unsupported_and_manual_control_remains_available(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let initial=devices[0].state.lock().unwrap().clone();
        for (i,method) in ["dry_run.start","dry_run.status","dry_run.stop"].iter().enumerate(){
            let id=format!("gone{i}");assert_eq!(srv.dispatch(&devices,request(&id,method,json!({"id":"dev"})))["error"]["code"],"UNSUPPORTED");
        }
        assert_eq!(*devices[0].state.lock().unwrap(),initial);
        {let mut s=devices[0].state.lock().unwrap();s["dry_run_active"]=json!(true);s["_dry_run_session"]=json!({"events":[]});}
        let snap=srv.dispatch(&devices,request("status","status",json!({})));
        assert!(!snap.to_string().contains("dry_run"));
        assert_eq!(srv.dispatch(&devices,request("manual","playback.control",json!({"id":"dev","action":"next"})))["result"]["accepted"],true);
        assert_eq!(rx.try_recv().unwrap()["action"],"next");
    }
    #[test]
    fn policy_preview_has_no_command_state_or_replay_effects(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let before=devices[0].state.lock().unwrap().clone();
        let counts=(srv.replay.len(),srv.commands.len(),srv.active.len(),srv.sequence);
        let a=srv.dispatch(&devices,request("p1","policy.preview",json!({"id":"dev"})));
        let b=srv.dispatch(&devices,request("p2","policy.preview",json!({"id":"dev"})));
        assert_eq!(a["ok"],true);assert_eq!(a["result"],b["result"]);
        assert_eq!(a["result"]["schema"],1);
        assert_eq!(a["result"]["actions"]["skip_ad"]["state"],"additional_checks");
        assert!(!a.to_string().contains("secret"));assert!(!a.to_string().contains("hidden"));
        assert_eq!(srv.dispatch(&devices,request("p3","policy.preview",json!({"id":"dev","execute":true})))["error"]["code"],"INVALID_ARGUMENT");
        assert_eq!(srv.dispatch(&devices,request("p4","policy.preview",json!({"id":"unknown"})))["error"]["code"],"NOT_FOUND");
        assert_eq!(*devices[0].state.lock().unwrap(),before);
        assert_eq!((srv.replay.len(),srv.commands.len(),srv.active.len(),srv.sequence),counts);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn observability_history_is_explicit_and_controller_identity_is_private(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        {let mut s=devices[0].state.lock().unwrap();s["observability_summary"]=json!({"schema":1,"health":"unknown","connection_failures":0,"control_failures":0,"latest":null});s["_observability_history"]=json!({"schema":1,"activity":[],"connections":[]});s["controllers"]=json!([{"name":"Fixture","self":true,"id":"PRIVATE"}]);}
        let snap=srv.dispatch(&devices,request("h1","status",json!({})));
        assert!(!snap.to_string().contains("_observability_history"));assert!(!snap.to_string().contains("PRIVATE"));
        assert_eq!(snap["result"]["devices"][0]["controllers"][0],json!({"name":"Fixture","self":true}));
        let result=srv.dispatch(&devices,request("h2","observability.get",json!({"id":"dev"})));
        assert_eq!(result["result"]["history"]["schema"],1);assert!(rx.try_recv().is_err());
        assert_eq!(srv.dispatch(&devices,request("h3","observability.get",json!({"id":"unknown"})))["error"]["code"],"NOT_FOUND");
    }
    #[test]
    fn controller_kind_public_allowlist_preserves_old_rows(){
        let(d,_rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let mut rows=vec![json!({"name":"Self","self":true,"client_kind":"mobile"}),
            json!({"name":"External","self":false,"client_kind":"mobile","clientName":"PRIVATE"}),
            json!({"name":"External","self":false,"client_kind":"desktop"}),
            json!({"name":"External","self":false,"client_kind":"web"}),
            json!({"name":"External","self":false,"client_kind":"PRIVATE"}),
            json!({"name":"External","self":false,"client_kind":true}),
            json!({"name":"External","self":false})];
        rows.extend((0..30).map(|_|json!({"name":"Extra","self":false})));
        devices[0].state.lock().unwrap()["controllers"]=json!(rows);
        let snap=srv.dispatch(&devices,request("h1","status",json!({})));
        assert!(!snap.to_string().contains("PRIVATE"));
        let out=snap["result"]["devices"][0]["controllers"].as_array().unwrap();
        assert_eq!(out.len(),32);assert_eq!(out[0],json!({"name":"Self","self":true}));
        assert_eq!(out[1],json!({"name":"External","self":false,"client_kind":"mobile"}));
        assert_eq!(out[2],json!({"name":"External","self":false,"client_kind":"desktop"}));
        assert_eq!(out[3],json!({"name":"External","self":false,"client_kind":"web"}));
        assert_eq!(out[4],out[6]);assert_eq!(out[5],out[6]);assert!(out[6].get("client_kind").is_none());
    }
    #[test]
    fn snooze_is_ephemeral_replay_safe_and_manual_control_remains_available(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let req=request("s1","snooze.set",json!({"id":"dev","mode":"15m"}));
        let first=srv.dispatch(&devices,req.clone());assert_eq!(first["result"]["snooze"]["active"],true);assert_eq!(first,srv.dispatch(&devices,req));
        assert!(rx.try_recv().is_err());assert_eq!(devices[0].state.lock().unwrap()["policy_overrides"]["skip_ads"],"1");
        assert_eq!(srv.dispatch(&devices,request("s2","snooze.set",json!({"id":"dev","mode":"video"})))["error"]["code"],"INVALID_ARGUMENT");
        let snap=srv.dispatch(&devices,request("s3","status",json!({})));assert_eq!(snap["result"]["devices"][0]["snooze"]["mode"],"15m");assert!(!snap.to_string().contains("_automation_snooze"));
        assert_eq!(srv.dispatch(&devices,request("s4","playback.control",json!({"id":"dev","action":"next"})))["ok"],true);assert_eq!(rx.try_recv().unwrap()["action"],"next");
        assert_eq!(srv.dispatch(&devices,request("s5","snooze.set",json!({"id":"dev","mode":"off"})))["result"]["snooze"]["active"],false);
    }
    #[test]
    fn manual_admission_is_capture_only_and_replay_safe(){
        let(d,_rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let h=rustwrt_cast_core::survey_diag::Handle::default();srv.register_debug("dev".into(),h.clone()).unwrap();
        devices[0].state.lock().unwrap()["connection"]=json!("disconnected");
        assert_eq!(srv.dispatch(&devices,request("off","playback.control",json!({"id":"dev","action":"play"})))["error"]["code"],"OFFLINE");
        assert_eq!(h.lock().unwrap().read()["records"],json!([]));h.lock().unwrap().start().unwrap();
        let req=request("SECRET-REQUEST","playback.control",json!({"id":"dev","action":"play_video","text":"abcdefghijk"}));
        let response=srv.dispatch(&devices,req.clone());assert_eq!(response["error"]["code"],"OFFLINE");assert_eq!(response,srv.dispatch(&devices,req));
        let snap=h.lock().unwrap().read();let rows=snap["records"].as_array().unwrap();assert_eq!(rows.len(),2);
        assert_eq!(rows[0]["fields"][1]["value"],"requested");assert_eq!(rows[1]["fields"][1]["value"],"rejected");assert_eq!(rows[1]["fields"][2]["value"],"OFFLINE");
        assert!(!snap.to_string().contains("SECRET-REQUEST")&&!snap.to_string().contains("abcdefghijk"));
        devices[0].state.lock().unwrap()["connection"]=json!("connected");
        let req=request("SECRET-ACCEPTED","playback.control",json!({"id":"dev","action":"pause"}));
        let response=srv.dispatch(&devices,req.clone());assert_eq!(response["ok"],true);
        assert_eq!(response,srv.dispatch(&devices,req));
        let snap=h.lock().unwrap().read();let rows=snap["records"].as_array().unwrap();assert_eq!(rows.len(),4);
        assert_eq!(rows[2]["fields"][1]["value"],"requested");assert_eq!(rows[3]["fields"][1]["value"],"accepted");
        assert!(!snap.to_string().contains("SECRET-ACCEPTED"));
    }
    #[test]
    fn strict_envelope_errors_and_private_snapshot(){
        assert!(parse(br#"{"v":1,"id":"a","id":"b","method":"status","params":{}}"#).is_err());
        assert!(parse(br#"{"v":1,"id":"a","method":"status","params":{"x":1,"x":2}}"#).is_err());
        let(d,_)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let status=srv.dispatch(&devices,request("a","status",json!({})));
        assert_eq!(status["ok"],true);let device=&status["result"]["devices"][0];
        assert_eq!(status["result"]["resources"].as_object().unwrap().len(),2);
        assert!(status["result"]["resources"].get("memory_rss_bytes").is_some());
        assert!(status["result"]["resources"].get("cpu_percent").is_some());
        assert_eq!(device["connection"],"connected");
        assert!(device.get("access_token").is_none());assert!(device.get("screen_id").is_none());
        assert_eq!(srv.dispatch(&devices,request("b","pair.code",json!({})))["error"]["code"],"UNSUPPORTED");
        assert_eq!(srv.dispatch(&devices,json!({"v":2,"id":"c","method":"health","params":{}}))["error"]["code"],"VERSION");
        assert_eq!(srv.dispatch(&devices,request("bad id","health",json!({})))["error"]["code"],"INVALID_ARGUMENT");
        assert_eq!(srv.dispatch(&devices,request("d","device.show",json!({"id":"unknown"})))["error"]["code"],"NOT_FOUND");
        let h=srv.dispatch(&devices,request("h","health",json!({})));assert_eq!(h["result"]["core"]["protocol_api"],identity::PROTOCOL_API);
        assert_eq!(h["result"]["prefetch_video_metadata_active"],false);
        assert_eq!(h["result"]["core"]["prefetch_video_metadata"],false);
        assert_eq!(h["result"]["core"]["connection_states"],json!(["connected","disconnected"]));
        assert_eq!(h["result"]["core"]["connection_reasons"],json!([null,"offline","auth_error","network_error"]));
        assert_eq!(h["result"]["core"]["connection_retry_fields"],json!(["connection_reason","retry_count","retry_in_ms"]));
    }
    fn old_public_snapshot_fields(s:&Value)->Map<String,Value>{
        let mut normalized=s.clone();normalize_connection(&mut normalized);
        let mut out=Map::new();
        for &k in PUBLIC_SNAPSHOT_FIELDS {if let Some(v)=normalized.get(k){out.insert(k.into(),v.clone());}}
        out
    }
    fn snapshot_fixture(connection:&str,large:bool)->Value{
        let mut state=json!({"id":"dev","connection":connection,"connection_reason":"private reason","retry_count":"invalid","retry_in_ms":42,"reported_name":"TV","reported_name_source":"lounge_receiver","reported_name_status":"available","reported_name_fields":{"name":"distinct","private":"invalid"},"last_reported_name":"https://private.invalid/","last_reported_name_source":"lounge_receiver","ad_mute_ms":123,"command_confirm_ms":55,"policy_overrides":{"skip_ads":"1","unknown":"private"},"lifetime_stats":{"ad_mutes":3,"secret":99},"private_internal":"secret"});
        if large {
            state["private_internal"]=json!("a".repeat(64*1024));
            state["queue"]=json!((0..100).map(|n|json!({"id":format!("fixture-{n}"),"title":"Fixture title"})).collect::<Vec<_>>());
            state["segments"]=Value::Array((0..1025).map(|n|json!({"start":n,"end":n+1,"secret":"not public"})).collect());
        }
        state
    }
    #[test]
    fn unresolved_audio_recovery_is_optional_public_diagnostic(){
        let srv=Server::with_epoch("epoch".into());
        let mut state=snapshot_fixture("connected",false);
        assert!(srv.snapshot(&state).get("audio_recovery_status").is_none());
        state["audio_recovery_status"]=json!("unresolved_after_reconnect");
        let snapshot=srv.snapshot(&state);
        assert_eq!(snapshot["audio_recovery_status"],"unresolved_after_reconnect");
        assert!(snapshot.get("private_internal").is_none());
    }
    #[test]
    fn optional_buffer_status_is_normalized_in_both_projections(){
        let mut s=json!({"connection":"connected","playback":1,"position_known":true,"ad_active":false,
            "command_pending":false,"auto_seek_pending":false,"buffered_fraction":0.5});
        assert_eq!(public_snapshot_fields(&s)["buffered_fraction"],0.5);
        let mut legacy=s.clone();normalize_connection(&mut legacy);assert_eq!(legacy["buffered_fraction"],0.5);
        for value in [Value::Null,json!("0.5"),json!(-0.1),json!(1.1)] {
            s["buffered_fraction"]=value;
            assert!(!public_snapshot_fields(&s).contains_key("buffered_fraction"));
        }
        s["buffered_fraction"]=json!(0.5);
        for (key,bad) in [("connection",json!("disconnected")),("playback",json!(2)),("position_known",json!(false)),
            ("ad_active",json!(true)),("command_pending",json!(true)),("auto_seek_pending",json!(true)),
            ("command_pending",Value::Null),("auto_seek_pending",Value::Null)]{
            let mut v=s.clone();v[key]=bad;
            assert!(!public_snapshot_fields(&v).contains_key("buffered_fraction"));
            normalize_connection(&mut v);assert!(v.get("buffered_fraction").is_none());
        }
    }
    #[test]
    fn filtered_snapshot_is_equivalent_to_legacy_projection(){
        assert!(PUBLIC_SNAPSHOT_FIELDS.windows(2).all(|pair|pair[0]<pair[1]));
        let srv=Server::with_epoch("epoch".into());
        for connection in ["connected","disconnected","unknown"] {
            for large in [false,true] {
                let state=snapshot_fixture(connection,large);let before=state.clone();
                let fields=public_snapshot_fields(&state);assert_eq!(fields,old_public_snapshot_fields(&state));
                let actual=srv.snapshot(&state);
                for (key,value) in fields {assert_eq!(actual.get(&key),Some(&value));}
                assert_eq!(actual["policy_overrides"],json!({"skip_ads":"1"}));
                assert_eq!(actual["lifetime_stats"],json!({"ad_mutes":3}));
                assert!(actual["command_id"].is_null());assert!(actual.get("private_internal").is_none());
                if large {assert_eq!(actual["segments"].as_array().unwrap().len(),1024);assert_eq!(actual["segments"][0],json!({"start":0,"end":1}));}
                assert_eq!(state,before);
            }
        }
        // Exercise both sides of the sparse/dense dispatch threshold,
        // including unknown internal fields that must never escape.
        for count in [31,32,33,71] {
            let mut state=json!({"connection":"connected"});
            for n in 1..count {state[format!("private_{n}")]=json!(n);}
            assert_eq!(public_snapshot_fields(&state),old_public_snapshot_fields(&state));
        }
        let mut dense=snapshot_fixture("disconnected",true);
        for &k in PUBLIC_SNAPSHOT_FIELDS {dense.as_object_mut().unwrap().entry(k).or_insert(Value::Null);}
        assert_eq!(public_snapshot_fields(&dense),old_public_snapshot_fields(&dense));
        let state=json!({});assert_eq!(public_snapshot_fields(&state),old_public_snapshot_fields(&state));
        let result=json!({"devices":[{"id":"dev"}],"resources":{"cpu_percent":0}});
        assert_eq!(reply("s",Ok(result.clone())),json!({"v":1,"id":"s","ok":true,"result":result}));
    }
    #[test]
    #[ignore = "manual release-mode snapshot microbenchmark; no timing threshold"]
    fn snapshot_projection_microbenchmark(){
        use std::hint::black_box;
        for large in [false,true] {for count in [1,8,64] {
            let states=(0..count).map(|_|snapshot_fixture("connected",large)).collect::<Vec<_>>();
            let old=|s:&Value|old_public_snapshot_fields(s);
            let new=|s:&Value|public_snapshot_fields(s);
            for s in &states {assert_eq!(old(s),new(s));}
            let mut old_ns=Vec::new();let mut new_ns=Vec::new();
            let reps=(1000/count).max(1);
            let run=|f:&dyn Fn(&Value)->Map<String,Value>| {let t=Instant::now();for _ in 0..reps {for s in &states {black_box(f(black_box(s)));}} t.elapsed().as_nanos()};
            for i in 0..7 {if i%2==0 {old_ns.push(run(&old));new_ns.push(run(&new));}else{new_ns.push(run(&new));old_ns.push(run(&old));}}
            old_ns.sort_unstable();new_ns.sort_unstable();
            eprintln!("snapshot_fixture large={large} devices={count} iterations={} old_median_ns={} new_median_ns={}",reps*count,old_ns[3],new_ns[3]);
        }}
    }
    #[test]
    fn v1_reported_name_fields_are_optional_and_hidden_when_disconnected() {
        let(d,_)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        {
            let mut s=devices[0].state.lock().unwrap();
            s["connection"]=json!("connected");
            s["reported_name"]=json!("Living room");
            s["reported_name_source"]=json!("lounge_receiver");
            s["reported_name_status"]=json!("available");
            s["last_reported_name"]=json!("Living room");s["last_reported_name_source"]=json!("lounge_receiver");
            s["receiver_raw_roster"]=json!({"name":"private fixture"});
            s["reported_name_fields"]=json!({"name":"generic","screenName":"distinct","deviceName":"absent","raw":"private fixture"});
            s["reported_name_auth_fields"]=json!({"name":"private fixture","screenName":"absent","deviceName":"absent"});
        }
        let r=srv.dispatch(&devices,request("s","status",json!({})));
        let d=&r["result"]["devices"][0];
        assert_eq!(d["reported_name"],"Living room");
        assert_eq!(d["reported_name_source"],"lounge_receiver");
        assert_eq!(d["reported_name_status"],"available");
        assert!(d.get("receiver_raw_roster").is_none());
        assert_eq!(d["reported_name_fields"],json!({"name":"generic","screenName":"distinct","deviceName":"absent"}));
        assert!(d["reported_name_auth_fields"].is_null());
        devices[0].state.lock().unwrap()["connection"]=json!("disconnected");
        let r=srv.dispatch(&devices,request("s2","status",json!({})));
        let d=&r["result"]["devices"][0];
        assert!(d["reported_name"].is_null());
        assert!(d["reported_name_source"].is_null());
        assert_eq!(d["reported_name_status"],"unobserved");
        assert!(d["reported_name_fields"].is_null());
        assert_eq!(d["last_reported_name"],"Living room");assert_eq!(d["last_reported_name_source"],"lounge_receiver");
        devices[0].state.lock().unwrap()["last_reported_name"]=json!("https://private.invalid/");
        let r=srv.dispatch(&devices,request("s3","status",json!({})));
        assert!(r["result"]["devices"][0]["last_reported_name"].is_null());
    }
    #[test]
    fn v1_device_info_provenance_and_diagnostic_allowlist() {
        let(d,_)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        {
            let mut s=devices[0].state.lock().unwrap();
            s["connection"]=json!("connected");
            s["reported_name"]=json!("Brand Model");
            s["reported_name_source"]=json!("lounge_device_info");
            s["reported_name_status"]=json!("available");
            s["reported_name_device_info_status"]=json!("available");
            s["reported_name_device_info_fields"]=json!({"brand":"distinct","model":"distinct","extra":"private"});
            s["deviceInfo"]=json!({"private":"fixture"});
        }
        let r=srv.dispatch(&devices,request("s","status",json!({})));
        let d=&r["result"]["devices"][0];
        assert_eq!(d["reported_name"],"Brand Model");
        assert_eq!(d["reported_name_source"],"lounge_device_info");
        assert_eq!(d["reported_name_device_info_status"],"available");
        assert_eq!(d["reported_name_device_info_fields"],json!({"brand":"distinct","model":"distinct"}));
        assert!(d.get("deviceInfo").is_none());
        {
            let mut s=devices[0].state.lock().unwrap();
            s["reported_name_source"]=json!("private invalid source");
            s["reported_name_device_info_fields"]=json!({"brand":"private","model":"distinct"});
        }
        let r=srv.dispatch(&devices,request("s2","status",json!({})));
        let d=&r["result"]["devices"][0];
        assert!(d["reported_name"].is_null());
        assert!(d["reported_name_source"].is_null());
        assert!(d["reported_name_device_info_fields"].is_null());
        devices[0].state.lock().unwrap()["connection"]=json!("disconnected");
        let r=srv.dispatch(&devices,request("s3","status",json!({})));
        let d=&r["result"]["devices"][0];
        assert_eq!(d["reported_name_device_info_status"],"unobserved");
        assert!(d["reported_name_device_info_fields"].is_null());
    }
    #[test]
    fn v1_snapshot_is_strictly_two_state_with_retry_fields(){
        let(d,_)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        // Every legacy/internal transitional value normalizes away.
        for old in ["connecting","checking","reconnecting","offline","auth_error"] {
            {let mut s=devices[0].state.lock().unwrap();
             s["connection"]=json!(old);s["connection_reason"]=json!("offline");
             s["retry_count"]=json!(2);s["retry_in_ms"]=json!(1000);s["ad_skip_confirm_ms"]=json!(42);s["segment_fetch_ms"]=json!(17);s["command_confirm_ms"]=json!(9);}
            let status=srv.dispatch(&devices,request("s","status",json!({})));
            let device=&status["result"]["devices"][0];
            assert_eq!(device["connection"],"disconnected","{old}");
            assert_eq!(device["connection_reason"],"offline");
            assert_eq!(device["retry_count"],2);
            assert_eq!(device["retry_in_ms"],1000);
            for field in ["ad_skip_confirm_ms","segment_fetch_ms","command_confirm_ms"]{assert!(device[field].is_null());}
            assert!(device.get("access_token").is_none());
            let show=srv.dispatch(&devices,request("d","device.show",json!({"id":"dev"})));
            assert_eq!(show["result"]["device"]["connection"],"disconnected","{old}");
            let control=srv.dispatch(&devices,request("c","playback.control",json!({"id":"dev","action":"next"})));
            assert_eq!(control["error"]["code"],"OFFLINE","{old}");
        }
        // Connected clears reason/retry in the snapshot too.
        {let mut s=devices[0].state.lock().unwrap();s["connection"]=json!("connected");}
        let status=srv.dispatch(&devices,request("s2","status",json!({})));
        let device=&status["result"]["devices"][0];
        assert_eq!(device["connection"],"connected");
        assert!(device["connection_reason"].is_null());
        assert_eq!(device["retry_count"],0);
        assert!(device["retry_in_ms"].is_null());
        // Auto Mute policy contract is untouched by the state change.
        assert_eq!(device["policy_overrides"]["controller_mode"],"standard");
    }
    #[test]
    fn segment_index_admission_binds_internal_exact_seek_for_both_ipc_versions(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        {let mut s=devices[0].state.lock().unwrap();
            s["video_id"]=json!("abcdefghijk");s["position_known"]=json!(true);s["position"]=json!(12.);
            s["seek_start"]=json!(0.);s["seek_end"]=json!(90.);s["segments"]=json!([{"start":10.,"end":20.}]);}
        let accepted=srv.dispatch(&devices,request("seg","playback.control",json!({"id":"dev","action":"skip_segment","value":0})));
        assert_eq!(accepted["ok"],true);assert_eq!(rx.try_recv().unwrap()["_segment_target"],json!(["abcdefghijk",20.]));
        {let mut s=devices[0].state.lock().unwrap();s["command_pending"]=json!(false);s["command_status"]=json!("sent");}
        let legacy=super::super::rpc(&devices,json!({"method":"control","id":"dev","action":"skip_segment","value":0}),&mut srv).unwrap();
        assert_eq!(legacy,json!({"accepted":true}));assert_eq!(rx.try_recv().unwrap()["_segment_target"],json!(["abcdefghijk",20.]));
    }
    #[test]
    fn replay_conflict_command_history_and_v0_transition(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let q=request("m1","playback.control",json!({"id":"dev","action":"next"}));
        let accepted=srv.dispatch(&devices,q.clone());
        assert_eq!(accepted["ok"],true);let command=accepted["result"]["command_id"].as_str().unwrap().to_owned();
        let raw=rx.try_recv().unwrap();assert_eq!(raw["action"],"next");assert_eq!(raw["_command_ticket"],command);
        assert_eq!(srv.dispatch(&devices,q),accepted);assert!(rx.try_recv().is_err());
        assert_eq!(srv.dispatch(&devices,request("m1","playback.control",json!({"id":"dev","action":"pause"})))["error"]["code"],"CONFLICT");
        assert_eq!(srv.dispatch(&devices,request("busy","playback.control",json!({"id":"dev","action":"pause"})))["error"]["code"],"BUSY");
        {let mut s=devices[0].state.lock().unwrap();s["command_pending"]=json!(false);s["command_status"]=json!("sent");}
        let legacy=super::super::rpc(&devices,json!({"method":"control","id":"dev","action":"pause"}),&mut srv).unwrap();
        assert_eq!(legacy,json!({"accepted":true}));assert_eq!(rx.try_recv().unwrap()["action"],"pause");
        let prior=srv.dispatch(&devices,request("poll","command.status",json!({"id":"dev","command_id":command})));
        assert_eq!(prior["result"]["state"],"sent");
        assert_eq!(srv.dispatch(&devices,request("wrong","command.status",json!({"id":"dev","command_id":"other"})))["error"]["code"],"NOT_FOUND");
        let legacy_status=super::super::rpc(&devices,json!({"method":"status"}),&mut srv).unwrap();
        assert!(legacy_status["devices"][0].get("_command_ticket").is_none());
    }
    // Use the actual r4 server and its mutation queue. A discarded response
    // is not evidence that no side effect occurred. Across a fresh epoch,
    // leave the uncertain request unresolved; do not resubmit it.
    #[test]
    fn handoff_trial_lost_reply_is_not_replayed_after_epoch_change() {
        use super::super::handoff_trial::may_retry_mutation;
        let (d,rx)=fixture();let devices=[d];
        let mut old=Server::with_epoch("old".into());
        let q=request("lost","playback.control",json!({"id":"dev","action":"next"}));
        let accepted=old.dispatch(&devices,q.clone());
        assert_eq!(accepted["ok"],true);
        let command=accepted["result"]["command_id"].as_str().unwrap().to_owned();
        assert_eq!(rx.try_recv().unwrap()["_command_ticket"],command);
        // Same epoch, same ID, same params: actual replay cache, no duplicate.
        assert_eq!(old.dispatch(&devices,q.clone()),accepted);
        assert!(rx.try_recv().is_err());
        // The command finished but its acknowledgement was lost by the caller.
        {let mut s=devices[0].state.lock().unwrap();s["command_pending"]=json!(false);s["command_status"]=json!("sent");}
        let old_health=old.dispatch(&devices,request("h0","health",json!({})));
        drop(old);
        let mut new=Server::with_epoch("new".into());
        let new_health=new.dispatch(&devices,request("h1","health",json!({})));
        assert_eq!(new.dispatch(&devices,request("lookup","command.status",json!({"id":"dev","command_id":command})))["error"]["code"],"NOT_FOUND");
        if may_retry_mutation(old_health["result"]["epoch"].as_str(),
                              new_health["result"]["epoch"].as_str(),Some(1)) {
            // Deliberately gated: without this rule, fresh Server replay state
            // cannot recognize the old request and would enqueue it again.
            let _=new.dispatch(&devices,q);
        }
        assert!(rx.try_recv().is_err());
        // A separate explicit user request is not a retry.
        assert_eq!(new.dispatch(&devices,request("new-command","playback.control",json!({"id":"dev","action":"next"})))["ok"],true);
        assert_eq!(rx.try_recv().unwrap()["action"],"next");
    }
    #[test]
    fn quiesce_trial_actual_legacy_and_v1_mutations_are_blocked_together() {
        use super::super::quiesce_trial::Coordinator;
        let (mut d,rx)=fixture();
        let path=std::env::temp_dir().join(format!("sbtv-quiesce-policy-{}-{}.json",std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        assert!(!path.exists());
        d.policy=path.clone();let devices=[d];
        let mut srv=Server::with_epoch("trial".into());
        let gate=Coordinator::new([1]);
        srv.attach_trial_gate(gate.clone());
        let g=gate.prepare(Duration::from_secs(2)).unwrap();
        let v1=request("p","policy.set",json!({"id":"dev","key":"skip_ads","value":false}));
        assert_eq!(srv.dispatch(&devices,v1.clone())["error"]["code"],"BUSY");
        for method in ["debug.events.start","debug.events.stop"] {
            assert_eq!(srv.dispatch(&devices,request(method,method,json!({"id":"dev"})))["error"]["code"],"BUSY");
        }
        let v1_control=request("c","playback.control",json!({"id":"dev","action":"next"}));
        assert_eq!(srv.dispatch(&devices,v1_control.clone())["error"]["code"],"BUSY");
        let legacy=json!({"method":"policy","id":"dev","key":"skip_ads","value":"0"});
        assert!(super::super::rpc(&devices,legacy.clone(),&mut srv).is_err());
        assert!(super::super::rpc(&devices,json!({"method":"control","id":"dev","action":"next"}),&mut srv).is_err());
        assert!(!path.exists());assert!(rx.try_recv().is_err());
        assert_eq!(devices[0].state.lock().unwrap()["policy_overrides"]["skip_ads"],"1");
        assert_eq!(srv.dispatch(&devices,request("h","health",json!({})))["ok"],true);
        assert!(gate.abort(g));
        // None of the denied requests was queued or cached. A subsequent
        // explicit operation after abort uses the actual normal path.
        assert_eq!(srv.dispatch(&devices,v1)["ok"],true);
        assert!(path.exists());
        assert_eq!(srv.dispatch(&devices,v1_control)["ok"],true);
        assert_eq!(rx.try_recv().unwrap()["action"],"next");
        assert!(rx.try_recv().is_err());
        let _=std::fs::remove_file(path);
    }
    #[test]
    fn undo_accepts_no_caller_seek_target_or_private_snapshot() {
        let (d,_)=fixture();
        {let mut s=d.state.lock().unwrap();s["_undo_segment_target"]=json!(12.5);s["undo_segment_available"]=json!(true);}
        let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        let bad=srv.dispatch(&devices,request("undo-invalid","playback.control",json!({"id":"dev","action":"undo_segment","value":99})));
        assert_eq!(bad["error"]["code"],"INVALID_ARGUMENT");
        let status=srv.dispatch(&devices,request("undo-status","status",json!({})));
        assert!(status.to_string().contains("undo_segment_available"));
        assert!(!status.to_string().contains("_undo_segment_target"));
    }
    #[test]
    fn permanent_settings_bounds_have_distinct_api_errors_and_preserve_state(){
        let (mut d,rx)=fixture();
        let path=std::env::temp_dir().join(format!("sbtv-settings-ipc-limit-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        d.policy=path.clone();
        {let mut s=d.state.lock().unwrap();s["policy_overrides"]=super::super::resolve_policy(&json!({}),&json!({}),&json!({})).unwrap();}
        let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        for i in 0..8 {
            let r=srv.dispatch(&devices,request(&format!("profile-{i}"),"settings.mutate",
                json!({"id":"dev","revision":format!("epoch:{i}"),"action":"profile.save","name":format!("TV {i}")})));
            assert_eq!(r["ok"],true,"{r}");
        }
        let before=devices[0].state.lock().unwrap().clone();
        let bytes=std::fs::read(&path).unwrap();
        let ninth=request("ninth","settings.mutate",json!({"id":"dev","revision":"epoch:8","action":"profile.save","name":"Ninth"}));
        let result=srv.dispatch(&devices,ninth.clone());
        assert_eq!(result,failure(json!("ninth"),"PROFILE_LIMIT","Maximum 8 saved TV profiles",false));
        assert_eq!(srv.dispatch(&devices,ninth),result); // exact replay of rejection
        assert_eq!(*devices[0].state.lock().unwrap(),before);
        assert_eq!(std::fs::read(&path).unwrap(),bytes);
        // An explicit delete frees capacity. Retrying the old request ID
        // is still its original cached rejection, not a new mutation.
        let r=srv.dispatch(&devices,request("delete","settings.mutate",json!({"id":"dev","revision":"epoch:8","action":"profile.delete","name":"TV 0"})));
        assert_eq!(r["ok"],true);
        assert_eq!(srv.dispatch(&devices,request("ninth","settings.mutate",json!({"id":"dev","revision":"epoch:8","action":"profile.save","name":"Ninth"}))),result);
        let r=srv.dispatch(&devices,request("new-ninth","settings.mutate",json!({"id":"dev","revision":"epoch:9","action":"profile.save","name":"Ninth"})));
        assert_eq!(r["ok"],true);
        assert!(rx.try_recv().is_err());

        // Synthetic exact storage boundary; the production writer consumes
        // this same resolved-policy JSON. No profile-count error involved.
        {
            let mut s=devices[0].state.lock().unwrap();
            let mut p=super::super::resolve_policy(&json!({}),&json!({}),&json!({})).unwrap();
            p["padding"]=json!("");
            let n=4095-serde_json::to_vec(&p).unwrap().len();
            p["padding"]=json!("x".repeat(n));
            assert_eq!(serde_json::to_vec(&p).unwrap().len(),4095);
            assert_eq!(super::super::settings::commit(&mut s,&path,p,true),Ok(true));
        }
        let before=devices[0].state.lock().unwrap().clone();
        let bytes=std::fs::read(&path).unwrap();
        let revision=super::super::settings::revision_token(&before,"epoch");
        let r=srv.dispatch(&devices,request("oversize-profile","settings.mutate",json!({"id":"dev","revision":revision,"action":"profile.save","name":"Extra"})));
        assert_eq!(r,failure(json!("oversize-profile"),"POLICY_SIZE_LIMIT","Saved settings exceed 4095 bytes",false));
        let r=srv.dispatch(&devices,request("oversize-policy","policy.set",json!({"id":"dev","key":"minimum_skip_length","value":60})));
        assert_eq!(r,failure(json!("oversize-policy"),"POLICY_SIZE_LIMIT","Saved settings exceed 4095 bytes",false));
        assert_eq!(*devices[0].state.lock().unwrap(),before);
        assert_eq!(std::fs::read(&path).unwrap(),bytes);

        // Counter overflow is not a full replay window and must not wrap
        // or reset the revision. A smaller policy avoids size rejection.
        {
            let mut s=devices[0].state.lock().unwrap();
            let p=super::super::resolve_policy(&json!({}),&json!({}),&json!({})).unwrap();
            assert_eq!(super::super::settings::commit(&mut s,&path,p,true),Ok(true));
            s["_settings_revision"]=json!(u64::MAX);
        }
        let before=devices[0].state.lock().unwrap().clone();
        let bytes=std::fs::read(&path).unwrap();
        let r=srv.dispatch(&devices,request("exhausted","settings.mutate",json!({"id":"dev","revision":format!("epoch:{}",u64::MAX),"action":"profile.save","name":"Another"})));
        assert_eq!(r,failure(json!("exhausted"),"SETTINGS_REVISION_EXHAUSTED","Settings revision exhausted",false));
        assert_eq!(*devices[0].state.lock().unwrap(),before);
        assert_eq!(std::fs::read(&path).unwrap(),bytes);
        assert!(rx.try_recv().is_err());
        let _=std::fs::remove_file(path);
    }
    #[test]
    fn command_history_bound_still_reports_retryable_resource_limit(){
        let(d,rx)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        for i in 0..MAX_HISTORY {
            srv.commands.push_back(CommandRecord{id:format!("epoch:{i}"),device:"dev".into(),state:"sent",updated:Instant::now()});
        }
        let r=srv.dispatch(&devices,request("command-full","playback.control",json!({"id":"dev","action":"next"})));
        assert_eq!(r,failure(json!("command-full"),"RESOURCE_LIMIT","Bounded command history is full",true));
        assert!(rx.try_recv().is_err());
        assert_eq!(srv.sequence,0);
    }
    #[test]
    fn typed_policy_validation_and_bounded_replay(){
        assert_eq!(policy_value("skip_ads",&json!(true)).unwrap(),"1");
        assert!(policy_value("skip_ads",&json!("1")).is_err());
        assert_eq!(policy_value("minimum_skip_length",&json!(604800)).unwrap(),"604800");
        assert!(policy_value("minimum_skip_length",&json!(604801)).is_err());
        assert!(policy_value("skip_categories",&json!(["sponsor","sponsor"])).is_err());
        let(d,_)=fixture();let devices=[d];let mut srv=Server::with_epoch("epoch".into());
        for i in 0..MAX_HISTORY {
            let r=srv.dispatch(&devices,request(&format!("id{i}"),"playback.control",json!({"id":"dev","action":"invalid"})));
            assert_eq!(r["error"]["code"],"INVALID_ARGUMENT");
        }
        assert_eq!(srv.dispatch(&devices,request("limit","playback.control",json!({"id":"dev","action":"next"}))),failure(json!("limit"),"RESOURCE_LIMIT","Bounded command history is full",true));
    }
    #[test]
    fn debug_events_local_only_no_token_and_multi_tv() {
        use rustwrt_cast_core::survey_diag::{Handle, ReaderEpoch};
        let (d, _rx) = fixture(); let devices = [d];
        let mut srv = Server::with_epoch("epoch".into());
        let a = Handle::default(); let b = Handle::default();
        srv.register_debug("dev".into(), a.clone()).unwrap();
        srv.register_debug("dev2".into(), b.clone()).unwrap();
        // Registered paired TV can capture before any confirmed stream.
        let started = srv.dispatch(&devices, request("s1", "debug.events.start", json!({"id":"dev"})));
        assert_eq!(started["result"],json!({"started":true,"window_seconds":60,"max_events":256,"retained_events":32}));
        assert_eq!(srv.dispatch(&devices,request("s1","debug.events.start",json!({"id":"dev"}))),started);
        assert_eq!(srv.dispatch(&devices,request("s2","debug.events.start",json!({"id":"dev"})))["error"]["code"],"BUSY");
        assert_eq!(srv.dispatch(&devices,request("s3","debug.events.read",json!({"id":"dev","token":"secret"})))["error"]["code"],"INVALID_ARGUMENT");
        let reader=ReaderEpoch::begin(a.clone()).unwrap();reader.confirm();
        reader.observe("onPremiumOfferStateChange",&json!({"state":9,"canDismiss":true,"question":"SECRET"}));
        let read=srv.dispatch(&devices,request("s4","debug.events.read",json!({"id":"dev"})));
        assert_eq!(read["result"]["records"].as_array().unwrap().len(),3);assert!(!read.to_string().contains("SECRET"));
        reader.observe("onVolumeChanged",&json!({"muted":"false","volume":"37","token":"PRIVATE"}));
        let audio=srv.dispatch(&devices,request("s10","debug.events.read",json!({"id":"dev"})));
        assert_eq!(audio["result"]["records"][3]["fields"],json!([{"name":"muted","type":"string","value":false},{"name":"volume","type":"string","value":37}]));
        assert!(audio["result"]["records"][3]["elapsed_ms"].is_u64());assert!(!audio.to_string().contains("PRIVATE"));
        assert_eq!(srv.dispatch(&devices,request("s5","debug.events.start",json!({"id":"dev2"})))["result"]["started"],true);
        assert_eq!(srv.dispatch(&devices,request("s6","debug.events.read",json!({"id":"dev2"})))["result"]["records"],json!([]));
        // Unknown device, stop clears.
        let r = srv.dispatch(&devices, request("s7", "debug.events.read", json!({"id": "nope"})));
        assert_eq!(r["error"]["code"], "NOT_FOUND");
        let stopped = srv.dispatch(&devices, request("s8", "debug.events.stop", json!({"id": "dev"})));
        assert_eq!(stopped["result"], json!({"stopped": true}));
        let read = srv.dispatch(&devices, request("s9", "debug.events.read", json!({"id": "dev"})));
        assert_eq!(read["result"]["records"], json!([]));
        drop(reader);
    }
    #[test]
    fn auto_mute_policy_set_syncs_legacy_boolean() {
        assert_eq!(policy_value("auto_mute_mode", &json!("aggressive")).unwrap(), "aggressive");
        assert!(policy_value("auto_mute_mode", &json!("loud")).is_err());
        assert_eq!(policy_value("early_audio_restore", &json!(true)).unwrap(), "1");
        assert_eq!(policy_value("early_audio_restore", &json!(false)).unwrap(), "0");
        assert!(policy_value("early_audio_restore", &json!("1")).is_err());
        let (mut d, _rx) = fixture();
        let path = std::env::temp_dir().join(format!("sbtv-ipc-policy-{}-{}.json", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        d.policy = path.clone();
        let devices = [d];
        let mut srv = Server::with_epoch("epoch".into());
        let r = srv.dispatch(&devices, request("p1", "policy.set", json!({"id": "dev", "key": "auto_mute_mode", "value": "aggressive"})));
        assert_eq!(r["result"]["policies"]["auto_mute_mode"], "aggressive");
        assert_eq!(r["result"]["policies"]["mute_ads"], "0");
        let r = srv.dispatch(&devices, request("p2", "policy.set", json!({"id": "dev", "key": "mute_ads", "value": true})));
        assert_eq!(r["result"]["policies"]["auto_mute_mode"], "normal");
        assert_eq!(r["result"]["policies"]["mute_ads"], "1");
        let r = srv.dispatch(&devices, request("p3", "policy.set", json!({"id": "dev", "key": "auto_mute_mode", "value": "loud"})));
        assert_eq!(r["error"]["code"], "INVALID_ARGUMENT");
        let h = srv.dispatch(&devices, request("h1", "health", json!({})));
        assert_eq!(h["result"]["limits"]["debug_window_seconds"], 60);
        assert_eq!(h["result"]["limits"]["debug_max_events"], 256);
        assert_eq!(h["result"]["limits"]["debug_retained_events"], 32);
        assert_eq!(h["result"]["core"]["auto_mute_modes"], json!(["off", "normal", "aggressive"]));
        assert!(h["result"]["core"]["capabilities"].as_array().unwrap().iter().any(|c| c == "debug.events.start"));
        let _ = std::fs::remove_file(path);
    }

}

#[cfg(test)]
#[test]
fn resource_measurements_are_bounded_and_monotonic(){
    assert_eq!(rss_bytes("100 25 0 0",4096),Some(102400));
    assert_eq!(rss_bytes("100 invalid",4096),None);
    assert_eq!(rss_bytes("100 25",0),None);
    assert_eq!(rss_bytes("100 18446744073709551615",4096),None);
    let t=Instant::now();let mut r=ProcessResources::default();
    assert_eq!(r.cpu_at(t,Some(100000)),None);
    assert_eq!(r.cpu_at(t+Duration::from_millis(500),Some(350000)),None);
    assert_eq!(r.cpu_at(t+Duration::from_secs(1),Some(600000)),Some(50.0));
    assert_eq!(r.cpu_at(t+Duration::from_secs(2),Some(2100000)),Some(150.0));
    assert_eq!(r.cpu_at(t+Duration::from_secs(3),Some(0)),None);
    assert_eq!(r.cpu_at(t+Duration::from_secs(4),None),None);
    assert_eq!(r.cpu_at(t+Duration::from_secs(5),Some(1000)),None);
}
