//! Actual SSH I/O loop, independent of Tauri, used unchanged by transport tests.
use std::sync::Arc;
use tokio::sync::{mpsc,Notify};
use russh::{client,ChannelMsg,Disconnect};
pub enum SessionCommand {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Disconnect,
}

#[async_trait::async_trait]
pub trait Output:Send+Sync {async fn room(&self)->bool;async fn push(&self,bytes:&[u8])->Result<(),()>;async fn wake(&self){tokio::time::sleep(std::time::Duration::from_millis(8)).await;}}
pub async fn run<H:client::Handler,O:Output>(channel:&mut russh::Channel<client::Msg>,rx:&mut mpsc::Receiver<SessionCommand>,session:&client::Handle<H>,output:O,ka_interval:std::time::Duration,interrupt:Arc<Notify>)->String {
    // Explicit application-level keepalive. russh's built-in client keepalive
    // timer didn't keep VPN-tunnelled (WS-proxied) sessions alive in practice,
    // so we drive it ourselves: every 25s send keepalive@openssh.com (want_reply)
    // via the Handle's Msg channel — the server's reply generates bidirectional
    // traffic that resets the WS proxy's ~60s idle timeout. Harmless for direct
    // sessions too. First tick is immediate; consume it so we don't fire at t=0.
    let mut keepalive = tokio::time::interval(ka_interval);
    keepalive.tick().await;

    loop {
        let room=output.room().await;
        tokio::select! { biased;
            _ = interrupt.notified() => {
                if !matches!(tokio::time::timeout(std::time::Duration::from_secs(1),channel.data(&[3u8][..])).await,Ok(Ok(()))){return "SSH input stalled; session closed".into();}
            }
            _ = keepalive.tick() => {
                let _ = session.send_keepalive(true).await;
            }
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { return "channel closed".into(); };
                match cmd {
                    SessionCommand::Data(bytes) => {
                        // Ctrl+C can preempt an ordinary input write waiting on SSH flow control.
                        let result=tokio::select!{biased;
                            _=interrupt.notified()=>match tokio::time::timeout(std::time::Duration::from_secs(1),channel.data(&[3u8][..])).await{Ok(result)=>result,Err(_)=>return "SSH input stalled; session closed".into()},
                            result=channel.data(bytes.as_slice())=>result,
                        };
                        if let Err(e)=result{return format!("send error: {e}");}
                    }
                    SessionCommand::Resize { cols, rows } => {
                        if let Err(e) = channel.window_change(cols as u32, rows as u32, 0, 0).await {
                            return format!("resize error: {e}");
                        }
                    }
                    SessionCommand::Disconnect => {
                        let _ = channel.eof().await;
                        let _ = session.disconnect(Disconnect::ByApplication, "user closed", "en").await;
                        return "user disconnected".into();
                    }
                }
            }
            _ = output.wake(), if !room => {}
            msg = channel.wait(), if room => {
                let Some(msg) = msg else { return "server closed channel".into(); };
                match msg {
                    ChannelMsg::Data { data } => {
                        if output.push(&data).await.is_err(){return "SSH output packet exceeds buffer limit".into();}
                    }
                    ChannelMsg::ExtendedData { data, .. } => {
                        // stderr arrives here in some shells; merge into the same stream
                        if output.push(&data).await.is_err(){return "SSH output packet exceeds buffer limit".into();}
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        return format!("exit status {exit_status}");
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => {
                        return "channel eof/close".into();
                    }
                    _ => {}
                }
            }
        }
    }
}
