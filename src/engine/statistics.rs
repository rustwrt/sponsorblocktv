//! Bounded per-TV aggregate history. Five legacy lifetime keys remain at the top.
use serde_json::{json, Value};
use std::{fs::OpenOptions, io::{self, Read}, os::unix::fs::{MetadataExt, OpenOptionsExt}, path::{Path,PathBuf}, time::{SystemTime, UNIX_EPOCH}};
#[path="stats_timezone.rs"] mod timezone;
use timezone::Zone;
const KEYS: [&str;5] = ["skips","milliseconds","ad_skips","ad_milliseconds","ad_mutes"];
const CAP: [u64;5] = [1_000_000_000,9_007_199_254_740_991,1_000_000_000,9_007_199_254_740_991,1_000_000_000];
const FIRST: i64 = 18262; // 2020-01-01 UTC
const LAST: i64 = 47482;  // 2100-01-01 UTC, exclusive
const KEEP: i64 = 35;
const MAX_BYTES: u64 = 16 * 1024;
fn valid_day(day:i64)->bool { (FIRST..LAST).contains(&day) }
fn opt_day(v:&Value)->Option<Option<i64>> { if v.is_null(){Some(None)}else{v.as_i64().filter(|d|valid_day(*d)).map(Some)} }
fn valid_epoch(t:i64)->bool{valid_day(t.div_euclid(86400))}
pub(super) fn utc_now()->Option<i64>{
    let t=i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    valid_epoch(t).then_some(t)
}
/// Local civil day-of-week (Monday=0) and minute, using the same reloadable
/// router timezone as statistics; never silently guess UTC on bad clock/TZ.
pub(super) fn local_week_minute()->Option<(u8,u16)>{
    let t=utc_now()?;
    let zone=timezone::system_zone()?;
    let local=t+i64::from(zone.offset_at(t));
    Some(((local.div_euclid(86400)+3).rem_euclid(7) as u8,
          (local.rem_euclid(86400)/60) as u16))
}
#[cfg(test)]
pub(super) fn utc_day()->Option<i64>{utc_now().map(|t|t.div_euclid(86400))}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct CalendarStamp(i64,Option<Zone>,Option<i32>,bool);
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Calendar { pub(super) now:Option<i64>, zone:Option<Zone> }
impl Calendar {
    pub(super) fn current()->Self{Self{now:utc_now(),zone:timezone::system_zone()}}
    pub(super) fn stamp(self)->Option<CalendarStamp>{
        let now=self.now?;let offset=self.zone.map(|z|z.offset_at(now));Some(CalendarStamp((now+i64::from(offset.unwrap_or(0))).div_euclid(86400),self.zone,offset,true))
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Counts([u64;5]);
impl Counts {
    fn parse(v:&Value, strict:bool)->Option<Self>{
        let obj=v.as_object()?; if strict && obj.len()!=5{return None;}
        let mut out=[0;5]; for i in 0..5 {out[i]=obj.get(KEYS[i])?.as_u64()?; if out[i]>CAP[i]{return None;}} Some(Self(out))
    }
    fn value(self)->Value{json!({"skips":self.0[0],"milliseconds":self.0[1],"ad_skips":self.0[2],"ad_milliseconds":self.0[3],"ad_mutes":self.0[4]})}
    pub(super) fn public(self)->Value{let s=self.0[1] as f64/1000.;let a=self.0[3] as f64/1000.;json!({"skips":self.0[0],"ad_skips":self.0[2],"ad_mutes":self.0[4],"seconds":s,"ad_seconds":a,"total_seconds":s+a})}
    pub(super) fn event(kind:&str,seconds:f64)->Option<Self>{
        let ms=if seconds.is_finite(){(seconds.clamp(0.,604800.)*1000.) as u64}else{0};
        Some(Self(match kind{"skips"=>[1,ms,0,0,0],"ad_skips"=>[0,0,1,ms,0],"ad_mutes"=>[0,0,0,0,1],_=>return None}))
    }
    pub(super) fn add(&mut self,delta:Self)->Self{let mut applied=[0;5];for i in 0..5{let n=self.0[i].saturating_add(delta.0[i]).min(CAP[i]);applied[i]=n-self.0[i];self.0[i]=n;}Self(applied)}
    fn diff(self,older:Self)->Option<Self>{let mut d=[0;5];for i in 0..5{d[i]=self.0[i].checked_sub(older.0[i])?;}Some(Self(d))}
    fn any(self)->bool{self.0.iter().any(|v|*v>0)}
}
#[derive(Debug,Clone)]struct Bucket{day:i64,counts:Counts}
#[derive(Debug,Clone)]struct History{start:Option<i64>,high:Option<i64>,accounted:Counts,unknown:Counts,partial_through:Option<i64>,pending:bool,buckets:Vec<Bucket>}
impl History{
    fn legacy(total:Counts)->Self{Self{start:None,high:None,accounted:total,unknown:total,partial_through:None,pending:total.any(),buckets:vec![]}}
    fn parse(v:&Value,total:Counts)->Option<Self>{
        if v.as_object()?.len()!=9 || v.get("schema")?.as_u64()!=Some(1) || v.get("day_basis")?.as_str()!=Some("utc"){return None;}
        let start=opt_day(v.get("start_day")?)?;let high=opt_day(v.get("high_day")?)?;let partial_through=opt_day(v.get("partial_through_day")?)?;
        match (start,high){(None,None)=>{},(Some(s),Some(h)) if s<=h=>{},_=>return None}
        if partial_through.is_some_and(|p|high.is_none_or(|h|p>h)){return None;}
        let accounted=Counts::parse(v.get("accounted")?,true)?;let mut unknown=Counts::parse(v.get("unbucketed")?,true)?;
        let mut pending=v.get("unknown_pending")?.as_bool()?;if pending&&!unknown.any(){return None;}
        let rows=v.get("buckets")?.as_array()?;if rows.len()>KEEP as usize{return None;}
        let mut buckets=vec![];let mut last=None;let mut aggregate=unknown;
        for row in rows{
            if row.as_object()?.len()!=2{return None;}
            let day=row.get("day")?.as_i64()?;let counts=Counts::parse(row.get("counts")?,true)?;
            if !valid_day(day)||day<start?||day<high?-KEEP+1||day>high?||last.is_some_and(|x|day<=x){return None;}
            for i in 0..5 {aggregate.0[i]=aggregate.0[i].checked_add(counts.0[i])?;if aggregate.0[i]>accounted.0[i]{return None;}}
            buckets.push(Bucket{day,counts});last=Some(day);
        }
        for i in 0..5 {if aggregate.0[i]>accounted.0[i]{return None;}}
        // Old Core may have updated lifetime counters while preserving the
        // unknown nested history. Never invent dates for those increments.
        let gap=total.diff(accounted)?;unknown.add(gap);pending|=gap.any();
        Some(Self{start,high,accounted:total,unknown,partial_through,pending,buckets})
    }
    fn value(&self)->Value{json!({"schema":1,"day_basis":"utc","start_day":self.start,"high_day":self.high,"accounted":self.accounted.value(),"unbucketed":self.unknown.value(),"partial_through_day":self.partial_through,"unknown_pending":self.pending,"buckets":self.buckets.iter().map(|b|json!({"day":b.day,"counts":b.counts.value()})).collect::<Vec<_>>()})}
    fn record(&mut self,day:Option<i64>,delta:Counts,total:Counts){
        if let Some(day)=day.filter(|d|valid_day(*d)&&self.high.is_none_or(|h|*d>=h)){
            if self.start.is_none(){self.start=Some(day);}
            self.high=Some(day);
            if self.pending{self.partial_through=Some(day);self.pending=false;}
            self.buckets.retain(|b|b.day>=day-KEEP+1);
            if self.buckets.last().is_none_or(|b|b.day!=day){self.buckets.push(Bucket{day,counts:Counts::default()});}
            self.buckets.last_mut().unwrap().counts.add(delta);
        }else{self.unknown.add(delta);self.pending=true;}
        self.accounted=total;
    }
    fn period(&self,start:i64,today:i64)->Value{
        let mut c=Counts::default();for b in &self.buckets{if (start..=today).contains(&b.day){c.add(b.counts);}}
        let mut v=c.public();v["start_day"]=json!(start);v["end_day"]=json!(today);
        v["partial"]=json!(self.start.is_none_or(|d|start<=d)||self.pending||self.partial_through.is_some_and(|d|start<=d));v
    }
}
fn month_start(day:i64)->i64{
    let leap=|y:i64|y%4==0&&(y%100!=0||y%400==0);
    let mut n=day;let mut y=1970i64;loop{let l=if leap(y){366}else{365};if n<l{break;}n-=l;y+=1;}
    for l in [31,if leap(y){29}else{28},31,30,31,30,31,31,30,31,30,31]{if n<l{break;}n-=l;}day-n
}
// A compact bounded timestamp history, distinct from the existing UTC file.
// Retention is limited by both age and event count, so heavily used TVs can
// report partial periods rather than consuming unbounded flash or RAM.
const LOCAL_KEEP_SECONDS:i64=36*86400;
const LOCAL_KEEP_EVENTS:usize=1024;
const LOCAL_MAX_BYTES:u64=128*1024;
#[derive(Debug,Clone,Copy)]struct Event{at:i64,counts:Counts}
#[derive(Debug,Clone,Default)]struct LocalHistory{
    high:Option<i64>, // UTC high water; rejects backward-clock events
    coverage_after:Option<i64>, // incomplete at and before this UTC timestamp
    pending:bool, // unknown event; extend incomplete coverage when clock credible
    events:std::collections::VecDeque<Event>,
}
fn canonical_digest(value:&Value)->String{
    openssl::sha::sha256(value.to_string().as_bytes()).iter().map(|v|format!("{v:02x}")).collect()
}
pub(super) fn local_path(path:&Path)->PathBuf{path.with_extension("local.json")}
fn read_private(path:&Path,max:u64)->io::Result<Option<Value>>{
    let err=||io::Error::new(io::ErrorKind::InvalidData,"invalid statistics record");
    let f=match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(path){
        Ok(f)=>f,Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(None),Err(e)=>return Err(e)};
    let m=f.metadata()?;if !m.is_file()||m.uid()!=unsafe{libc::geteuid()}||m.mode()&0o077!=0||m.len()>max{return Err(err());}
    let mut bytes=Vec::new();f.take(max+1).read_to_end(&mut bytes)?;if bytes.len() as u64>max{return Err(err());}
    serde_json::from_slice(&bytes).map(Some).map_err(|_|err())
}
fn opt_epoch(v:&Value)->Option<Option<i64>>{if v.is_null(){Some(None)}else{v.as_i64().filter(|t|valid_epoch(*t)).map(Some)}}
impl LocalHistory{
    fn value(&self,canonical:&Value)->Value{
        json!({"schema":1,"canonical_sha256":canonical_digest(canonical),"high":self.high,
            "coverage_after":self.coverage_after,"pending":self.pending,
            "events":self.events.iter().map(|e|[e.at as u64,e.counts.0[0],e.counts.0[1],e.counts.0[2],e.counts.0[3],e.counts.0[4]]).collect::<Vec<_>>()})
    }
    fn parse(v:&Value,canonical:&Value,total:Counts,history:&History)->Option<Self>{
        if v.as_object()?.len()!=6||v["schema"]!=1||v["canonical_sha256"].as_str()?!=canonical_digest(canonical){return None;}
        let high=opt_epoch(v.get("high")?)?;let coverage_after=opt_epoch(v.get("coverage_after")?)?;
        if high.is_some()!=coverage_after.is_some()||coverage_after.is_some_and(|c|high.is_none_or(|h|c>h)){return None;}
        let pending=v["pending"].as_bool()?;
        let rows=v["events"].as_array()?;if rows.len()>LOCAL_KEEP_EVENTS{return None;}
        let mut events=std::collections::VecDeque::new();let mut aggregate=Counts::default();let mut last=None;
        for row in rows{
            let row=row.as_array()?;if row.len()!=6{return None;}
            let at=row[0].as_i64()?;if !valid_epoch(at)||at>high?||at<high?-LOCAL_KEEP_SECONDS||last.is_some_and(|p|at<=p){return None;}
            let mut counts=Counts::default();for i in 0..5{
                let n=row[i+1].as_u64()?;if n>CAP[i]{return None;}counts.0[i]=n;
                aggregate.0[i]=aggregate.0[i].checked_add(n)?;if aggregate.0[i]>total.0[i]{return None;}
            }
            if !counts.any(){return None;}
            last=Some(at);events.push_back(Event{at,counts});
        }
        if last!=high{return None;}
        let local=Self{high,coverage_after,pending,events};
        if let Some(h)=history.high{
            // For every retained UTC day, exact events are a subset of the
            // canonical aggregate. A malformed sidecar must never inflate
            // totals or fabricate dates through out-of-bucket counts.
            for (day,counts) in local.by_utc_day(){
                if day>h{return None;}
                if day>=h-KEEP+1{
                    let combined=history.buckets.iter().find(|b|b.day==day)?.counts;
                    combined.diff(counts)?;
                }
            }
        }else if !local.events.is_empty(){return None;}
        Some(local)
    }
    fn record(&mut self,now:Option<i64>,delta:Counts){
        let Some(at)=now else{self.pending=true;return;};
        if self.coverage_after.is_none()||self.pending{self.coverage_after=Some(at);self.pending=false;}
        self.high=Some(at);
        if let Some(last)=self.events.back_mut().filter(|e|e.at==at){last.counts.add(delta);}
        else{self.events.push_back(Event{at,counts:delta});}
        while self.events.len()>LOCAL_KEEP_EVENTS||self.events.front().is_some_and(|e|e.at<at-LOCAL_KEEP_SECONDS){
            let dropped=self.events.pop_front().unwrap();
            self.coverage_after=Some(self.coverage_after.unwrap_or(dropped.at).max(dropped.at));
        }
    }
    fn by_utc_day(&self)->std::collections::BTreeMap<i64,Counts>{
        let mut days=std::collections::BTreeMap::<i64,Counts>::new();
        for e in &self.events{days.entry(e.at.div_euclid(86400)).or_default().add(e.counts);}
        days
    }
    fn periods(&self,zone:Zone,now:i64,history:&History)->Value{
        let today=zone.day(now);
        let week=today-(today+3).rem_euclid(7);
        let (y,m,_)=timezone::civil(today);let month=timezone::civil_day(y,m,1);
        if !valid_day(today)||!valid_day(week)||!valid_day(month){return Value::Null;}
        let mut counts=[Counts::default();3];
        for event in &self.events{
            let day=zone.day(event.at);
            for (i,start) in [today,week,month].iter().enumerate(){if (*start..=today).contains(&day){counts[i].add(event.counts);}}
        }
        // Preserve exact legacy aggregate contributions only when an entire
        // UTC day lies inside the requested local range. Subtract timestamped
        // events first to prevent double counting. If the UTC day straddles a
        // boundary, omit the unsplittable remainder and report incomplete.
        let days=self.by_utc_day();
        let mut ambiguous=[false;3];
        for b in &history.buckets{
            let Some(remainder)=b.counts.diff(days.get(&b.day).copied().unwrap_or_default())else{return Value::Null;};
            if !remainder.any(){continue;}
            let (lo,hi)=zone.utc_day_bounds(b.day);
            for (i,start) in [today,week,month].iter().enumerate(){
                if lo>=*start&&hi<=today{counts[i].add(remainder);}
                else if hi>=*start&&lo<=today{ambiguous[i]=true;}
            }
        }
        let mut out=json!({"basis":"local"});
        let offset=zone.offset_at(now);if offset%60==0{out["utc_offset_minutes"]=json!(offset/60);}
        for (i,(name,start,end)) in [
            ("day",today,today),("week",week,week+6),("month",month,timezone::month_end(today))
        ].into_iter().enumerate(){
            let mut row=counts[i].public();
            row["start_day"]=json!(start);row["end_day"]=json!(today);row["range_end_day"]=json!(end);
            // Conservative if any unknown events, time regression, migration
            // or eviction touched the period. A day with no event remains zero
            // when coverage proves it complete. Never infer legacy timestamps.
            row["partial"]=json!(ambiguous[i]||self.pending||self.coverage_after.is_none_or(|c|start<=zone.coverage_last_day(c)));
            out[name]=row;
        }
        out
    }
}
#[derive(Debug,Clone)]pub(super) struct Store{total:Counts,history:History,local:LocalHistory}
impl Default for Store{fn default()->Self{Self{total:Counts::default(),history:History::legacy(Counts::default()),local:LocalHistory::default()}}}
impl Store{
    fn parse(v:&Value)->Option<Self>{
        let map=v.as_object()?;let total=Counts::parse(v,false)?;
        let history=match map.get("history"){None if map.len()==5=>History::legacy(total),Some(h) if map.len()==6=>History::parse(h,total)?,_=>return None};Some(Self{total,history,local:LocalHistory::default()})
    }
    pub(super) fn read(path:&Path)->io::Result<Self>{
        let err=||io::Error::new(io::ErrorKind::InvalidData,"invalid statistics record");
        let Some(v)=read_private(path,MAX_BYTES)?else{return Ok(Self::default());};
        let mut store=Self::parse(&v).ok_or_else(err)?;
        // Legacy canonical file remains authoritative. Restore, rollback, a
        // crash between two atomic saves or tampering can invalidate sidecar
        // identity; then preserve lifetime/UTC history and start local coverage
        // from the next trustworthy event instead of reallocating old counts.
        if let Ok(Some(side))=read_private(&local_path(path),LOCAL_MAX_BYTES){
            if let Some(local)=LocalHistory::parse(&side,&v,store.total,&store.history){store.local=local;}
        }
        Ok(store)
    }
    pub(super) fn total(&self)->Counts{self.total}
    pub(super) fn record_at(&mut self,delta:Counts,now:Option<i64>)->bool{
        let applied=self.total.add(delta);if !applied.any(){return false;}
        // Second-resolution clock regressions are unassignable, including
        // regressions within the same UTC day; don't invent a local timestamp.
        let now=now.filter(|t|valid_epoch(*t)&&self.local.high.is_none_or(|h|*t>=h)&&
            self.history.high.is_none_or(|d|t.div_euclid(86400)>=d));
        self.history.record(now.map(|t|t.div_euclid(86400)),applied,self.total);
        self.local.record(now,applied);
        true
    }
    pub(super) fn local_value(&self,canonical:&Value)->Value{self.local.value(canonical)}
    fn credible_calendar(&self,cal:Calendar)->bool{
        cal.now.is_some_and(|t|valid_epoch(t)&&self.local.high.is_none_or(|h|t>=h)&&self.history.high.is_none_or(|d|t.div_euclid(86400)>=d))
    }
    pub(super) fn calendar_stamp(&self,cal:Calendar)->Option<CalendarStamp>{
        let mut stamp=cal.stamp()?;stamp.3=self.credible_calendar(cal);Some(stamp)
    }
    pub(super) fn calendar_periods(&self,cal:Calendar)->Value{
        let Some(now)=cal.now.filter(|_|self.credible_calendar(cal))else{return Value::Null;};
        match cal.zone{
            Some(zone)=>self.local.periods(zone,now,&self.history),
            None=>self.periods(Some(now.div_euclid(86400))),
        }
    }
    pub(super) fn value(&self)->Value{let mut v=self.total.value();v["history"]=self.history.value();v}
    #[cfg(test)]
    pub(super) fn record(&mut self,delta:Counts,day:Option<i64>)->bool{
        let applied=self.total.add(delta);if !applied.any(){return false;}self.history.record(day,applied,self.total);true
    }
    fn periods(&self,day:Option<i64>)->Value{
        let Some(today)=day.filter(|d|valid_day(*d)&&self.history.high.is_none_or(|h|*d>=h))else{return Value::Null;};
        json!({"basis":"utc","day":self.history.period(today,today),"week":self.history.period(today-(today+3).rem_euclid(7),today),"month":self.history.period(month_start(today),today)})
    }
}
// RPC allowlist. Never serialize a future/internal history field.
pub(super) fn public_periods(v:&Value)->Value{
    let Some(basis)=v["basis"].as_str().filter(|s|matches!(*s,"utc"|"local"))else{return Value::Null;};
    let mut out=json!({"basis":basis});
    if basis=="local" {
        if let Some(offset)=v.get("utc_offset_minutes"){
            let Some(n)=offset.as_i64().filter(|n|(-1440..=1440).contains(n))else{return Value::Null;};
            out["utc_offset_minutes"]=json!(n);
        }
    }
    for p in ["day","week","month"]{
        let row=&v[p];let Some(start)=row["start_day"].as_i64().filter(|d|valid_day(*d))else{return Value::Null;};let Some(end)=row["end_day"].as_i64().filter(|d|valid_day(*d)&&*d>=start&&*d-start<=30)else{return Value::Null;};let Some(partial)=row["partial"].as_bool()else{return Value::Null;};
        let mut stats=json!({"start_day":start,"end_day":end,"partial":partial});
        if basis=="local" {
            let Some(range_end)=row["range_end_day"].as_i64().filter(|d|valid_day(*d)&&*d>=end&&*d-start<=30)else{return Value::Null;};
            stats["range_end_day"]=json!(range_end);
        }
        for k in ["skips","ad_skips","ad_mutes"]{let Some(n)=row[k].as_u64().filter(|n|*n<=1_000_000_000)else{return Value::Null;};stats[k]=json!(n);}
        for k in ["seconds","ad_seconds","total_seconds"]{let Some(n)=row[k].as_f64().filter(|n|n.is_finite()&&*n>=0.&&*n<=18_014_398_509_482.)else{return Value::Null;};stats[k]=json!(n);}
        out[p]=stats;
    }out
}
#[cfg(test)]mod tests{
    use super::*;
    const TODAY:i64=20816; // 2026-12-29 UTC, Tuesday
    fn delta(kind:&str,secs:f64)->Counts{Counts::event(kind,secs).unwrap()}
    #[test]fn legacy_and_rollback_gaps_not_buckets(){
        let old=json!({"skips":5,"milliseconds":4000,"ad_skips":0,"ad_milliseconds":0,"ad_mutes":0});let mut v=Store::parse(&old).unwrap();
        assert_eq!(v.history.unknown.0[0],5);v.record(delta("skips",0.5),Some(TODAY));assert_eq!(v.total.0[0],6);assert_eq!(v.periods(Some(TODAY))["day"]["skips"],1);
        let mut legacy=v.value();legacy["skips"]=json!(8);legacy["milliseconds"]=json!(5500);let mut resumed=Store::parse(&legacy).unwrap();
        assert_eq!(resumed.history.unknown.0[0],7);assert_eq!(resumed.periods(Some(TODAY+1))["day"]["skips"],0);assert_eq!(resumed.periods(Some(TODAY+1))["day"]["partial"],true);
        resumed.record(delta("skips",0.5),Some(TODAY+1));assert_eq!(resumed.periods(Some(TODAY+2))["day"]["partial"],false);
        let snapshot=resumed.value();assert_eq!(Store::parse(&snapshot).unwrap().value(),snapshot);let mut corrupt=snapshot;corrupt["skips"]=json!(0);assert!(Store::parse(&corrupt).is_none());
    }
    #[test]fn calendar_bounds_and_saturation(){
        let mut v=Store::default();for day in (TODAY-80)..=TODAY{v.record(delta("skips",1.),Some(day));}assert_eq!(v.total.0[0],81);assert_eq!(v.history.buckets.len(),35);
        let p=v.periods(Some(TODAY));assert_eq!(p["day"]["skips"],1);assert_eq!(p["week"]["skips"],2);assert_eq!(p["month"]["skips"],29);
        assert!(serde_json::to_vec(&v.value()).unwrap().len()<8192);let mut capped=Store::parse(&json!({"skips":CAP[0],"milliseconds":CAP[1],"ad_skips":0,"ad_milliseconds":0,"ad_mutes":0})).unwrap();assert!(!capped.record(delta("skips",1.),Some(TODAY)));
    }
    #[test]fn clock_unknown_and_mute_not_savings(){
        let mut v=Store::default();v.record(delta("ad_mutes",9.),Some(TODAY));v.record(delta("ad_mutes",0.),Some(TODAY-1));v.record(delta("ad_skips",1.5),None);
        assert_eq!(v.total.0[3],1500);assert_eq!(v.history.unknown.0[4],1);assert_eq!(v.history.unknown.0[2],1);assert!(v.periods(Some(TODAY-1)).is_null());assert_eq!(v.periods(Some(TODAY))["day"]["partial"],true);
    }
    #[test]fn private_statistics_file_validation(){
        use std::os::unix::fs::{symlink,DirBuilderExt};
        let path=std::env::temp_dir().join(format!("sbtv-stats-{}-{}",std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let result=(|| {
            use std::io::Write;
            let f=path.join("stats.json");
            assert!(Store::read(&f).is_ok());
            let mut out=OpenOptions::new().create_new(true).write(true).mode(0o600).open(&f).unwrap();
            out.write_all(&serde_json::to_vec(&Counts::default().value()).unwrap()).unwrap();drop(out);
            assert!(Store::read(&f).is_ok());
            let link=path.join("link");symlink(&f,&link).unwrap();assert!(Store::read(&link).is_err());
            std::fs::write(&f,b"bad json").unwrap();assert!(Store::read(&f).is_err());
            std::fs::write(&f,vec![b'0';MAX_BYTES as usize+1]).unwrap();assert!(Store::read(&f).is_err());
        })();
        std::fs::remove_dir_all(&path).unwrap();result
    }
    fn local_calendar(now:i64,tz:&str)->Calendar{Calendar{now:Some(now),zone:Some(Zone::parse(tz).unwrap())}}
    #[test]fn local_day_week_month_and_timezone_change_are_exact(){
        let t=TODAY*86400+18*3600;
        let mut v=Store::default();
        v.record_at(delta("skips",1.),Some(t-86400));
        v.record_at(delta("ad_skips",1.5),Some(t));
        v.record_at(delta("ad_mutes",0.),Some(t+1));
        let utc=v.calendar_periods(local_calendar(t+1,"UTC0"));
        let vn=v.calendar_periods(local_calendar(t+1,"<+07>-7"));
        assert_eq!(utc["day"]["start_day"],TODAY);assert_eq!(vn["day"]["start_day"],TODAY+1);
        assert_eq!(vn["day"]["ad_skips"],1);assert_eq!(vn["day"]["skips"],0);
        assert_eq!(vn["day"]["partial"],false);assert_eq!(vn["week"]["start_day"],TODAY-1);
        assert_eq!(vn["week"]["range_end_day"],TODAY+5);
        assert_eq!(vn["month"]["range_end_day"],TODAY+2);
        assert_eq!(vn["utc_offset_minutes"],420);
        let west=v.calendar_periods(local_calendar(t+1,"EST5"));
        assert_eq!(west["day"]["start_day"],TODAY);
        assert_eq!(west["month"]["ad_skips"],1);
        assert_eq!(v.total.0[0],1);assert_eq!(v.total.0[2],1);assert_eq!(v.total.0[4],1);
        assert_eq!(public_periods(&vn),vn);
    }
    #[test]fn local_history_legacy_and_eviction_are_partial(){
        let canonical=json!({"skips":500,"milliseconds":40000,"ad_skips":0,"ad_milliseconds":0,"ad_mutes":0});
        let mut v=Store::parse(&canonical).unwrap();let t=TODAY*86400;
        assert_eq!(v.calendar_periods(local_calendar(t,"UTC0"))["day"]["partial"],true);
        v.record_at(delta("skips",1.),Some(t));
        for i in 1..=(LOCAL_KEEP_EVENTS as i64){v.record_at(delta("skips",1.),Some(t+i));}
        let now=t+LOCAL_KEEP_EVENTS as i64;
        assert_eq!(v.local.events.len(),LOCAL_KEEP_EVENTS);
        let p=v.calendar_periods(local_calendar(now,"UTC0"));assert_eq!(p["day"]["skips"],LOCAL_KEEP_EVENTS+1);assert_eq!(p["day"]["partial"],true);
        let future=now+86400;let p=v.calendar_periods(local_calendar(future,"UTC0"));assert_eq!(p["day"]["skips"],0);assert_eq!(p["day"]["partial"],false);
        let c=v.value();let side=v.local_value(&c);
        assert!(serde_json::to_vec(&side).unwrap().len() as u64<=LOCAL_MAX_BYTES);
        assert!(LocalHistory::parse(&side,&c,v.total,&v.history).is_some());
        let mut replaced=c.clone();replaced["skips"]=json!(v.total.0[0]+1);
        assert!(LocalHistory::parse(&side,&replaced,v.total,&v.history).is_none());
    }
    #[test]fn legacy_utc_days_inside_local_week_count_without_reassigning(){
        let mut v=Store::default();let t=TODAY*86400+4*3600; // local Tuesday
        v.record(delta("skips",1.),Some(TODAY-1)); // UTC Monday crosses Tue locally
        v.record(delta("ad_skips",2.),Some(TODAY)); // UTC Tue may extend into Wed
        v.record_at(delta("skips",1.),Some(t));
        let p=v.calendar_periods(local_calendar(t,"<+07>-7"));
        assert_eq!(p["day"]["skips"],1);assert_eq!(p["week"]["skips"],2);
        assert_eq!(p["week"]["ad_skips"],0);assert_eq!(p["week"]["partial"],true);
        let p=v.calendar_periods(local_calendar(t+86400,"<+07>-7"));
        assert_eq!(p["week"]["ad_skips"],1);assert_eq!(p["week"]["skips"],2);
    }
    #[test]fn sidecar_private_identity_restore_lifecycle(){
        use std::os::unix::fs::{symlink,DirBuilderExt};
        use std::io::Write;
        let dir=std::env::temp_dir().join(format!("sbtv-local-stats-{}-{}",std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path=dir.join("tv-stats-test.json");let side=local_path(&path);let t=TODAY*86400;
        let mut store=Store::default();store.record_at(delta("skips",1.),Some(t));let c=store.value();
        let write=|path:&Path,bytes:&[u8]|{let mut f=OpenOptions::new().create_new(true).write(true).mode(0o600).open(path).unwrap();f.write_all(bytes).unwrap();};
        write(&path,c.to_string().as_bytes());write(&side,store.local_value(&c).to_string().as_bytes());
        assert_eq!(Store::read(&path).unwrap().local.events.len(),1);
        // Rollback preserves canonical structure and may increment totals;
        // stale sidecar must not misattribute those increments or erase them.
        std::fs::remove_file(&path).unwrap();let mut legacy=c.clone();legacy["skips"]=json!(2);legacy["milliseconds"]=json!(2000);
        write(&path,legacy.to_string().as_bytes());let loaded=Store::read(&path).unwrap();
        assert_eq!(loaded.total.0[0],2);assert!(loaded.local.events.is_empty());
        assert_eq!(loaded.calendar_periods(local_calendar(t,"<+07>-7"))["day"]["partial"],true);
        std::fs::remove_file(&side).unwrap();symlink(&path,&side).unwrap();assert!(Store::read(&path).unwrap().local.events.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]fn local_clock_regression_marks_unknown_and_stamp_changes(){
        let mut v=Store::default();let t=TODAY*86400+18000;
        v.record_at(delta("skips",1.),Some(t));
        let before=v.calendar_stamp(local_calendar(t,"UTC0"));
        let regressed=v.calendar_stamp(local_calendar(t-1,"UTC0"));
        assert_ne!(before,regressed);assert!(v.calendar_periods(local_calendar(t-1,"UTC0")).is_null());
        v.record_at(delta("skips",1.),Some(t-1));
        assert_eq!(v.total.0[0],2);
        assert_eq!(v.calendar_periods(local_calendar(t,"UTC0"))["day"]["skips"],1);
        assert_eq!(v.calendar_periods(local_calendar(t,"UTC0"))["day"]["partial"],true);
        v.record_at(delta("skips",1.),Some(t+86400));
        assert_eq!(v.calendar_periods(local_calendar(t+86400,"UTC0"))["day"]["partial"],true);
    }
    #[test]fn corrupt_bucket_and_rpc_allowlist(){
        let mut v=Store::default();v.record(delta("skips",1.),Some(TODAY));let mut a=v.value();let b=a["history"]["buckets"][0].clone();a["history"]["buckets"].as_array_mut().unwrap().push(b);assert!(Store::parse(&a).is_none());
        let mut p=v.periods(Some(TODAY));p["day"]["unexpected"]=json!("test");p["private"]=json!("test");let public=public_periods(&p);assert_eq!(public["day"]["skips"],1);assert!(public["day"].get("unexpected").is_none());assert!(public.get("private").is_none());
    }
}
