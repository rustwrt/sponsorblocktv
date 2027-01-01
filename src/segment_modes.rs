// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic, downgrade-safe per-category segment policy; mark-only intervals
//! never extend, create, or trigger an automatic seek.
use serde_json::{json, Value};

pub const CATEGORIES: [&str; 10] = ["sponsor","selfpromo","intro","outro","music_offtopic",
    "interaction","exclusive_access","preview","filler","hook"];
pub const KEY: &str = "segment_category_modes";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { Auto, Mark, Ignore }
impl Mode {
    pub(crate) fn parse(s: &str)->Option<Self>{ match s { "auto"=>Some(Self::Auto), "mark"=>Some(Self::Mark), "ignore"=>Some(Self::Ignore), _=>None } }
    fn text(self)->&'static str{match self{Self::Auto=>"auto",Self::Mark=>"mark",Self::Ignore=>"ignore"}}
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Plan([Mode;10]);
impl Plan {
    fn index(cat:&str)->Option<usize>{CATEGORIES.iter().position(|v|*v==cat)}
    pub fn empty()->Self{Self([Mode::Ignore;10])}
    pub fn parse(raw:&str)->Option<Self>{
        if raw.len()>250{return None}
        let mut plan=Self::empty();let mut seen=[false;10];
        for entry in raw.split(','){
            let (cat,mode)=entry.split_once(':')?;
            let i=Self::index(cat)?;
            if seen[i]{return None}
            plan.0[i]=Mode::parse(mode)?;seen[i]=true;
        }
        seen.iter().all(|x|*x).then_some(plan)
    }
    pub fn typed(v:&Value)->Option<Self>{
        let obj=v.as_object()?;
        if obj.len()!=CATEGORIES.len(){return None}
        let mut plan=Self::empty();
        for (i,cat) in CATEGORIES.iter().enumerate(){plan.0[i]=Mode::parse(obj.get(*cat)?.as_str()?)?;}
        Some(plan)
    }
    pub fn as_typed(&self)->Value {
        let mut obj=serde_json::Map::new();
        for(i,cat) in CATEGORIES.iter().enumerate(){obj.insert((*cat).into(),json!(self.0[i].text()));}
        Value::Object(obj)
    }
    pub fn legacy(raw:&str)->Option<Self>{
        let mut plan=Self::empty();
        if raw=="none"{return Some(plan)}
        if raw.len()>=200{return None}
        for cat in raw.split(','){plan.0[Self::index(cat)?]=Mode::Auto;}
        Some(plan)
    }
    pub fn legacy_value(v:&Value)->Option<Self>{
        if let Some(raw)=v.as_str(){return Self::legacy(raw)}
        let a=v.as_array()?;if a.len()>10{return None}
        let mut plan=Self::empty();
        for v in a{plan.0[Self::index(v.as_str()?)?]=Mode::Auto;}
        Some(plan)
    }
    pub fn from_policy(p:&Value)->Self{
        if let Some(v)=p.get(KEY){return v.as_str().and_then(Self::parse).unwrap_or_else(Self::empty)}
        Self::legacy_value(&p["skip_categories"]).unwrap_or_else(Self::empty)
    }
    pub fn encode(&self)->String{
        CATEGORIES.iter().enumerate().map(|(i,c)|format!("{c}:{}",self.0[i].text())).collect::<Vec<_>>().join(",")
    }
    fn categories(&self, predicate:impl Fn(Mode)->bool)->String{
        let value=CATEGORIES.iter().enumerate().filter(|(i,_)|predicate(self.0[*i])).map(|(_,c)|*c).collect::<Vec<_>>().join(",");
        if value.is_empty(){"none".into()}else{value}
    }
    pub fn auto_categories(&self)->String{self.categories(|m|m==Mode::Auto)}
    pub fn fetch_categories(&self)->String{self.categories(|m|m!=Mode::Ignore)}
    pub fn mode(&self,cat:&str)->Mode{Self::index(cat).map(|i|self.0[i]).unwrap_or(Mode::Ignore)}
    pub(crate) fn set_mode(&mut self,cat:&str,mode:Mode)->Option<()> {
        self.0[Self::index(cat)?]=mode;Some(())
    }
    pub fn write(&self,p:&mut Value){
        p[KEY]=json!(self.encode());p["skip_categories"]=json!(self.auto_categories());
    }
    // Legacy callers edit only the automatic set. Preserve hidden mark-only
    // categories that were not explicitly switched to auto.
    pub fn apply_legacy_edit(&mut self,auto:&Self){
        for(i,m)in auto.0.iter().enumerate(){
            if *m==Mode::Auto{self.0[i]=Mode::Auto}else if self.0[i]==Mode::Auto{self.0[i]=Mode::Ignore;}
        }
    }
}

fn num(v:&Value)->Option<f64>{v.as_f64().or_else(||v.as_str()?.parse().ok()).filter(|n|n.is_finite())}
fn merge(mut rows:Vec<(f64,f64,Value)>,minimum:f64,mark:bool)->Vec<Value>{
    rows.sort_by(|a,b|a.0.total_cmp(&b.0));let mut out:Vec<Value>=vec![];
    for (start,end,id) in rows{
        if let Some(prev)=out.last_mut(){let last=prev["end"].as_f64().unwrap();if last>=start{prev["end"]=json!(end.max(last));prev["UUID"].as_array_mut().unwrap().push(id);continue;}}
        let mut row=json!({"start":start,"end":end,"UUID":[id]});if mark{row["mode"]=json!("mark");}out.push(row);
    }
    out.retain(|v|v["end"].as_f64().unwrap()-v["start"].as_f64().unwrap()>=minimum);out
}
pub fn merge_items(plan:&Plan,items:&[Value],minimum:f64)->Value{
    if !minimum.is_finite()||!(0.0..=604800.0).contains(&minimum){return Value::Null}
    let(mut auto,mut mark)=(vec![],vec![]);
    for row in items.iter().take(1024){
        let Some(c)=row["category"].as_str()else{continue};
        if !row["actionType"].is_null()&&row["actionType"]!="skip"{continue}
        let(Some(start),Some(end))=(num(&row["segment"][0]),num(&row["segment"][1]))else{continue};
        if start<0.||end<=start||end>604800.{continue}
        let item=(start,end,row["UUID"].clone());match plan.mode(c){Mode::Auto=>auto.push(item),Mode::Mark=>mark.push(item),Mode::Ignore=>{}}
    }
    let mut rows=merge(auto,minimum,false);rows.extend(merge(mark,minimum,true));
    // Auto rows precede marks on equal starts. Each lane is merged alone.
    rows.sort_by(|a,b|a["start"].as_f64().unwrap().total_cmp(&b["start"].as_f64().unwrap()));
    Value::Array(rows)
}
#[cfg(test)]mod tests{
    use super::*;
    fn row(cat:&str,a:f64,b:f64)->Value{json!({"category":cat,"segment":[a,b],"UUID":"fixture","actionType":"skip"})}
    #[test]fn exact_modes_and_downgrade(){
        let mut plan=Plan::legacy("sponsor").unwrap();plan.0[2]=Mode::Mark;
        assert_eq!(Plan::parse(&plan.encode()),Some(plan.clone()));
        assert_eq!(Plan::typed(&plan.as_typed()),Some(plan.clone()));
        let mut p=json!({});plan.write(&mut p);
        assert_eq!(p["skip_categories"],"sponsor");assert_eq!(plan.fetch_categories(),"sponsor,intro");
        assert!(Plan::parse("sponsor:auto,sponsor:mark").is_none());
        let mut bad=plan.as_typed();bad["future"]=json!("auto");assert!(Plan::typed(&bad).is_none());
        plan.apply_legacy_edit(&Plan::legacy("outro").unwrap());
        assert_eq!(plan.mode("intro"),Mode::Mark);assert_eq!(plan.auto_categories(),"outro");
    }
    #[test]fn mark_overlap_does_not_extend_auto(){
        let mut p=Plan::legacy("sponsor").unwrap();p.0[2]=Mode::Mark;
        let r=merge_items(&p,&[row("sponsor",10.,15.),row("intro",12.,30.)],0.);
        assert_eq!(r[0]["end"],15.);assert!(r[0]["mode"].is_null());
        assert_eq!(r[1]["end"],30.);assert_eq!(r[1]["mode"],"mark");
    }
    #[test]fn legacy_auto_merge_and_ignore(){
        let p=Plan::legacy("sponsor,intro").unwrap();
        let r=merge_items(&p,&[row("sponsor",10.,15.),row("intro",12.,30.),row("filler",0.,100.)],0.);
        assert_eq!(r.as_array().unwrap().len(),1);assert_eq!(r[0]["end"],30.);
        assert_eq!(merge_items(&p,&[row("sponsor",10.,12.)],5.),json!([]));
    }
}
