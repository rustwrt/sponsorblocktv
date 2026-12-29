//! Router-local civil dates from OpenWrt's /etc/TZ POSIX timezone file.
//! No process-global TZ mutation; reload at a bounded interval.
use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, sync::{Mutex,OnceLock}, time::{Duration,Instant}};
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
enum RuleDay { Julian(u16), Ordinal(u16), MonthWeekDay(u8,u8,u8) }
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
struct Rule { day:RuleDay, seconds:i32 }
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
struct Dst { offset:i32, start:Rule, end:Rule }
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub(super) struct Zone { offset:i32, dst:Option<Dst> }

pub(super) fn civil(day:i64)->(i64,i64,i64){
    let z=day+719468;let era=z.div_euclid(146097);let doe=z-era*146097;
    let yoe=(doe-doe/1460+doe/36524-doe/146096)/365;
    let y=yoe+era*400;let doy=doe-(365*yoe+yoe/4-yoe/100);let mp=(5*doy+2)/153;
    let d=doy-(153*mp+2)/5+1;let m=mp+if mp<10{3}else{-9};
    (y+i64::from(m<=2),m,d)
}
pub(super) fn civil_day(y:i64,m:i64,d:i64)->i64{
    let y=y-i64::from(m<=2);let era=y.div_euclid(400);let yoe=y-era*400;
    let mp=m+if m>2{-3}else{9};let doy=(153*mp+2)/5+d-1;
    era*146097+yoe*365+yoe/4-yoe/100+doy-719468
}
fn leap(y:i64)->bool{y%4==0&&(y%100!=0||y%400==0)}
fn next_month(y:i64,m:i64)->i64{if m==12{civil_day(y+1,1,1)}else{civil_day(y,m+1,1)}}
pub(super) fn month_end(day:i64)->i64{let (y,m,_)=civil(day);next_month(y,m)-1}
impl Rule {
    fn epoch(self,year:i64,prior_offset:i32)->i64{
        let jan=civil_day(year,1,1);
        let day=match self.day{
            RuleDay::Julian(n)=>jan+i64::from(n)-1+i64::from(leap(year)&&n>=60),
            RuleDay::Ordinal(n)=>jan+i64::from(n),
            RuleDay::MonthWeekDay(m,w,d)=>{
                let m=i64::from(m);let first=civil_day(year,m,1);
                let first_wd=(first+4).rem_euclid(7); // Sunday = 0
                let mut at=first+(i64::from(d)-first_wd).rem_euclid(7)+7*(i64::from(w)-1);
                if at>=next_month(year,m){at-=7;}at
            }
        };
        day*86400+i64::from(self.seconds)-i64::from(prior_offset)
    }
}
struct Parser<'a>{s:&'a [u8],i:usize}
impl Parser<'_>{
    fn peek(&self)->Option<u8>{self.s.get(self.i).copied()}
    fn eat(&mut self,c:u8)->bool{if self.peek()==Some(c){self.i+=1;true}else{false}}
    fn number(&mut self,max:u32)->Option<u32>{
        let start=self.i;let mut n=0u32;
        while let Some(b @ b'0'..=b'9')=self.peek(){n=n.checked_mul(10)?.checked_add(u32::from(b-b'0'))?;self.i+=1;if n>max{return None;}}
        (self.i>start).then_some(n)
    }
    fn name(&mut self)->Option<()>{
        let quoted=self.eat(b'<');let start=self.i;
        while self.peek().is_some_and(|b|if quoted{b.is_ascii_alphanumeric()||b==b'+'||b==b'-'}else{b.is_ascii_alphabetic()}){self.i+=1;}
        if self.i-start<3 || quoted&&!self.eat(b'>'){return None;}Some(())
    }
    fn clock(&mut self,max:u32)->Option<i32>{
        let sign=if self.eat(b'-'){-1}else{self.eat(b'+');1};let h=self.number(max)?;
        let m=if self.eat(b':'){self.number(59)?}else{0};
        let s=if self.eat(b':'){self.number(59)?}else{0};
        Some(sign*((h*3600+m*60+s) as i32))
    }
    fn rule(&mut self)->Option<Rule>{
        let day=if self.eat(b'M'){
            let m=self.number(12)?;if m==0||!self.eat(b'.'){return None;}
            let w=self.number(5)?;if w==0||!self.eat(b'.'){return None;}let d=self.number(6)?;
            RuleDay::MonthWeekDay(m as u8,w as u8,d as u8)
        }else if self.eat(b'J'){let n=self.number(365)?;if n==0{return None;}RuleDay::Julian(n as u16)}
        else{RuleDay::Ordinal(self.number(365)? as u16)};
        let seconds=if self.eat(b'/'){self.clock(167)?}else{7200};
        Some(Rule{day,seconds})
    }
}
impl Zone{
    pub(super) fn parse(s:&str)->Option<Self>{
        let s=s.trim();if s.len()>256||!s.is_ascii(){return None;}
        let mut p=Parser{s:s.as_bytes(),i:0};p.name()?;
        let offset=-p.clock(24)?;if offset.abs()>86400{return None;}
        if p.peek().is_none(){return Some(Self{offset,dst:None});}
        p.name()?;
        let dst_offset=if p.peek()==Some(b','){offset.checked_add(3600)?}else{-p.clock(24)?};
        if dst_offset.abs()>86400||!p.eat(b','){return None;}
        let start=p.rule()?;if !p.eat(b','){return None;}let end=p.rule()?;
        if p.peek().is_some(){return None;}
        Some(Self{offset,dst:Some(Dst{offset:dst_offset,start,end})})
    }
    pub(super) fn offset_at(self,epoch:i64)->i32{
        let Some(dst)=self.dst else{return self.offset;};
        let (year,_,_)=civil((epoch+i64::from(self.offset)).div_euclid(86400));
        // Find the most recent transition in UTC. This handles southern
        // hemisphere seasons and offset/extended-time crossings of New Year.
        let mut latest=None;
        for y in (year-1)..=(year+1){
            for (t,o) in [(dst.start.epoch(y,self.offset),dst.offset),(dst.end.epoch(y,dst.offset),self.offset)]{
                if t<=epoch&&latest.is_none_or(|(old,_)|t>old){latest=Some((t,o));}
            }
        }
        latest.map(|(_,o)|o).unwrap_or(self.offset)
    }
    pub(super) fn day(self,epoch:i64)->i64{(epoch+i64::from(self.offset_at(epoch))).div_euclid(86400)}
    // Conservative local date bounds of an entire UTC day, even across DST.
    // Never assign a legacy daily aggregate to a narrower period.
    pub(super) fn coverage_last_day(self,epoch:i64)->i64{
        // A DST transition moving midnight backwards can make earlier UTC
        // events land on a later civil day. Upper-bound all prior instants.
        let max_offset=self.dst.map_or(self.offset,|d|self.offset.max(d.offset));
        (epoch+i64::from(max_offset)).div_euclid(86400)
    }
    pub(super) fn utc_day_bounds(self,day:i64)->(i64,i64){
        let other=self.dst.map_or(self.offset,|d|d.offset);
        ((day*86400+i64::from(self.offset.min(other))).div_euclid(86400),
         ((day+1)*86400-1+i64::from(self.offset.max(other))).div_euclid(86400))
    }
}
pub(super) fn system_zone()->Option<Zone>{
    // OpenWrt's generated /etc/TZ is authoritative. Re-read even if symlink
    // target changes; don't use inherited TZ, which is stale after a UCI edit.
    type Cache=Option<(Instant,Option<Zone>)>;
    static CACHE:OnceLock<Mutex<Cache>>=OnceLock::new();
    let mut cache=CACHE.get_or_init(||Mutex::new(None)).lock().ok()?;
    if let Some((at,zone))=*cache{if at.elapsed()<Duration::from_secs(5){return zone;}}
    let zone=(||{let mut s=String::new();
        let file=OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/etc/TZ").ok()?;
        if !file.metadata().ok()?.is_file(){return None;}
        file.take(257).read_to_string(&mut s).ok()?;
        (s.len()<=256).then(||Zone::parse(&s)).flatten()})();
    *cache=Some((Instant::now(),zone));zone
}
#[cfg(test)]mod tests{
    use super::*;
    fn at(y:i64,m:i64,d:i64,h:i64)->i64{civil_day(y,m,d)*86400+h*3600}
    #[test]fn local_midnight_and_changed_zone(){
        let t=at(2026,12,29,18);let vn=Zone::parse("<+07>-7").unwrap();let utc=Zone::parse("UTC0").unwrap();
        assert_eq!(vn.day(t),civil_day(2026,12,30));assert_eq!(utc.day(t),civil_day(2026,12,29));
        assert_eq!(civil(vn.day(t)),(2026,12,30));
    }
    #[test]fn daylight_saving_north_and_south(){
        let us=Zone::parse("EST5EDT,M3.2.0,M11.1.0").unwrap();
        assert_eq!(us.offset_at(at(2026,3,8,6)),-18000);
        assert_eq!(us.offset_at(at(2026,3,8,7)),-14400);
        assert_eq!(us.offset_at(at(2026,11,1,5)),-14400);
        assert_eq!(us.offset_at(at(2026,11,1,6)),-18000);
        let au=Zone::parse("AEST-10AEDT-11,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(au.offset_at(at(2026,1,1,0)),39600);
        assert_eq!(au.offset_at(at(2026,7,1,0)),36000);
    }
    #[test]fn invalid_zone_is_not_guessed(){
        for s in ["America/New_York","EST5EDT","X0","AAA99","AAA0BBB,M0.1.0,M11.1.0","AAA0BBB,J0,J365","AAA0BBB,M3.1.0,M11.1.0xxx"]{assert!(Zone::parse(s).is_none(),"{s}");}
        assert_eq!(Zone::parse("IST-5:30").unwrap().offset_at(1),19800);
    }
}
