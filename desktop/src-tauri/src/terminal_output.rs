//! Bounded, lossless byte queue. The SSH reader stops polling when full;
//! UI pulls at most one small chunk and acknowledges it by requesting the next.
use std::collections::VecDeque;
pub const CAPACITY: usize = 1024 * 1024;
pub const CHUNK: usize = 8 * 1024;
pub const PACKET_RESERVE: usize = 64 * 1024;
#[derive(Default)]
pub struct OutputBuffer { bytes: VecDeque<u8>, pub ready: bool, pub closed: Option<String> }
impl OutputBuffer {
    pub fn room(&self) -> bool { self.bytes.len() <= CAPACITY - PACKET_RESERVE }
    pub fn push(&mut self, data: &[u8]) -> Result<(), ()> {
        if data.len() > CAPACITY - self.bytes.len() { return Err(()); }
        self.bytes.extend(data); Ok(())
    }
    pub fn take(&mut self) -> Vec<u8> {
        if !self.ready { return Vec::new(); }
        let n=self.bytes.len().min(CHUNK); self.bytes.drain(..n).collect()
    }
    pub fn len(&self)->usize { self.bytes.len() }
    pub fn empty(&self)->bool { self.bytes.is_empty() }
}
#[cfg(test)] mod tests {
 use super::*;
 #[test] fn bounded_lossless_and_ordered(){let mut b=OutputBuffer::default();b.ready=true;let bytes:Vec<_>=(0..CAPACITY).map(|n|(n%251)as u8).collect();b.push(&bytes).unwrap();assert!(!b.room());assert!(b.push(&[1]).is_err());let mut out=Vec::new();while !b.empty(){let p=b.take();assert!(p.len()<=CHUNK);out.extend(p);}assert_eq!(out,bytes);assert!(b.room());}
 #[test] fn not_ready_is_bounded_too(){let mut b=OutputBuffer::default();b.push(&vec![7;CAPACITY]).unwrap();assert!(b.take().is_empty());assert!(b.push(&[8]).is_err());b.ready=true;assert_eq!(b.take(),vec![7;CHUNK]);}
 #[test] fn independent_sessions(){let mut a=OutputBuffer::default();let mut b=OutputBuffer::default();a.push(&vec![1;CAPACITY]).unwrap();b.ready=true;b.push(b"ok").unwrap();assert_eq!(b.take(),b"ok");}
}
