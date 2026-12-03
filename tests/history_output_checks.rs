//! Injected as a private test module only by the runner wrapper; production is restored.
use super::*;
#[test]
fn a_full_recording_queue_never_blocks_another_session_and_warns_once(){
 let state=HistoryState::new();
 let (slow,slow_rx)=sync_channel(32);let slow_failed=Arc::new(AtomicBool::new(false));
 let (fast,fast_rx)=sync_channel(32);let fast_failed=Arc::new(AtomicBool::new(false));
 state.recorders.lock().unwrap().insert("slow".into(),RecorderHandle{sender:slow,failed:slow_failed.clone()});
 state.recorders.lock().unwrap().insert("fast".into(),RecorderHandle{sender:fast,failed:fast_failed});
 let block=vec![42;16*1024];
 for _ in 0..32{assert!(!state.record("slow",&block));}
 let began=Instant::now();assert!(state.record("slow",&block));
 assert!(state.recording_failed("slow"));assert!(!state.record("slow",&block));
 assert!(!state.record("fast","Привет".as_bytes()));
 match fast_rx.recv_timeout(Duration::from_millis(100)).unwrap(){RecordCommand::Data(bytes)=>assert_eq!(bytes,"Привет".as_bytes()),_=>panic!("wrong recording command")}
 state.finalize("slow");assert!(began.elapsed()<Duration::from_secs(1));
 assert_eq!(slow_rx.try_iter().count(),32);assert!(!state.recording_failed("fast"));
}
#[test]
fn stopped_recording_worker_is_explicitly_failed_not_silently_complete(){
 let state=HistoryState::new();let (sender,receiver)=sync_channel(32);drop(receiver);
 let failed=Arc::new(AtomicBool::new(false));
 state.recorders.lock().unwrap().insert("dead".into(),RecorderHandle{sender,failed});
 assert!(state.record("dead",b"must report loss"));assert!(state.recording_failed("dead"));
 assert!(!state.record("dead",b"one warning only"));state.finalize("dead");
}
