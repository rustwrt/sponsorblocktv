//! Bounded per-TV aggregate history. Five legacy lifetime keys remain at the top.
use serde_json::{json, Value};
use std::{fs::OpenOptions, io::{self, Read}, os::unix::fs::{MetadataExt, OpenOptionsExt}, path::Path, time::{SystemTime, UNIX_EPOCH}};
const KEYS: [&str;5] = ["skips","milliseconds","ad_skips","ad_milliseconds","ad_mutes"];
const CAP: [u64;5] = [1_000_000_000,9_007_199_254_740_991,1_000_000_000,9_007_199_254_740_991,1_000_000_000];
const FIRST: i64 = 18262; // 2020-01-01 UTC
const LAST: i64 = 47482;  // 2100-01-01 UTC, exclusive
const KEEP: i64 = 35;
const MAX_BYTES: u64 = 16 * 1024;
fn valid_day(day:i64)->bool { (FIRST..LAST).contains(&day) }
fn opt_day(v:&Value)->Option<Option<i64>> { if v.is_null(){Some(None)}else{v.as_i64().filter(|d|valid_day(*d)).map(Some)} }
pub(super) fn utc_day()->Option<i64>{
    let d=i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()/86400).ok()?;
    valid_day(d).then_some(d)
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
#[derive(Debug,Clone)]pub(super) struct Store{total:Counts,history:History}
impl Default for Store{fn default()->Self{Self{total:Counts::default(),history:History::legacy(Counts::default())}}}
impl Store{
    fn parse(v:&Value)->Option<Self>{
        let map=v.as_object()?;let total=Counts::parse(v,false)?;
        let history=match map.get("history"){None if map.len()==5=>History::legacy(total),Some(h) if map.len()==6=>History::parse(h,total)?,_=>return None};Some(Self{total,history})
    }
    pub(super) fn read(path:&Path)->io::Result<Self>{
        let err=||io::Error::new(io::ErrorKind::InvalidData,"invalid statistics record");
        let f=match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(path){Ok(f)=>f,Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(Self::default()),Err(e)=>return Err(e)};
        let m=f.metadata()?;if !m.is_file()||m.uid()!=unsafe{libc::geteuid()}||m.mode()&0o077!=0||m.len()>MAX_BYTES{return Err(err());}
        let mut bytes=Vec::new();f.take(MAX_BYTES+1).read_to_end(&mut bytes)?;if bytes.len() as u64>MAX_BYTES{return Err(err());}
        let v:Value=serde_json::from_slice(&bytes).map_err(|_|err())?;Self::parse(&v).ok_or_else(err)
    }
    pub(super) fn total(&self)->Counts{self.total}
    pub(super) fn value(&self)->Value{let mut v=self.total.value();v["history"]=self.history.value();v}
    pub(super) fn record(&mut self,delta:Counts,day:Option<i64>)->bool{
        let applied=self.total.add(delta);if !applied.any(){return false;}self.history.record(day,applied,self.total);true
    }
    pub(super) fn periods(&self,day:Option<i64>)->Value{
        let Some(today)=day.filter(|d|valid_day(*d)&&self.history.high.is_none_or(|h|*d>=h))else{return Value::Null;};
        json!({"basis":"utc","day":self.history.period(today,today),"week":self.history.period(today-(today+3).rem_euclid(7),today),"month":self.history.period(month_start(today),today)})
    }
}
// RPC allowlist. Never serialize a future/internal history field.
pub(super) fn public_periods(v:&Value)->Value{
    if v["basis"].as_str()!=Some("utc"){return Value::Null;}
    let mut out=json!({"basis":"utc"});
    for p in ["day","week","month"]{
        let row=&v[p];let Some(start)=row["start_day"].as_i64().filter(|d|valid_day(*d))else{return Value::Null;};let Some(end)=row["end_day"].as_i64().filter(|d|valid_day(*d)&&*d>=start&&*d-start<=30)else{return Value::Null;};let Some(partial)=row["partial"].as_bool()else{return Value::Null;};
        let mut stats=json!({"start_day":start,"end_day":end,"partial":partial});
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
    #[test]fn corrupt_bucket_and_rpc_allowlist(){
        let mut v=Store::default();v.record(delta("skips",1.),Some(TODAY));let mut a=v.value();let b=a["history"]["buckets"][0].clone();a["history"]["buckets"].as_array_mut().unwrap().push(b);assert!(Store::parse(&a).is_none());
        let mut p=v.periods(Some(TODAY));p["day"]["unexpected"]=json!("test");p["private"]=json!("test");let public=public_periods(&p);assert_eq!(public["day"]["skips"],1);assert!(public["day"].get("unexpected").is_none());assert!(public.get("private").is_none());
    }
}
