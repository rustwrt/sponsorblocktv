//! In-flight control-write accounting across resets and recovery.
use serde_json::{json,Value};
use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
pub(super) const WRITE_BUSY:&str="_control_write_busy";
#[derive(Default)] pub(super) struct Writes(Arc<AtomicUsize>);
pub(super) struct WriteTicket(Arc<AtomicUsize>);
impl Drop for WriteTicket{fn drop(&mut self){self.0.fetch_sub(1,Ordering::Release);}}
impl Writes{
 pub(super) fn reserve(&self,s:&mut Value)->WriteTicket{self.0.fetch_add(1,Ordering::AcqRel);s[WRITE_BUSY]=json!(true);WriteTicket(self.0.clone())}
 pub(super) fn publish(&self,s:&mut Value){let busy=self.0.load(Ordering::Acquire)!=0;if s[WRITE_BUSY].as_bool()!=Some(busy){s[WRITE_BUSY]=json!(busy);}}
}
#[cfg(test)]mod tests{use super::*;
 #[test]fn write_tickets_remain_busy_until_every_writer_drops(){let mut s=json!({});let w=Writes::default();let a=w.reserve(&mut s);let b=w.reserve(&mut s);assert_eq!(s[WRITE_BUSY],true);drop(a);w.publish(&mut s);assert_eq!(s[WRITE_BUSY],true);drop(b);w.publish(&mut s);assert_eq!(s[WRITE_BUSY],false);}
}
