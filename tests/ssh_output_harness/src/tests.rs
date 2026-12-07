use super::{ssh_flow,terminal_output::{OutputBuffer,CAPACITY}};
use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}};
use russh::{client,server,Channel,ChannelId};
use russh::server::Server as _;
use tokio::sync::{Mutex,Notify,mpsc};
use tokio::io::AsyncWriteExt;
use std::time::{Duration,Instant};
#[derive(Clone)]struct Remote {mode:String,stop:Arc<AtomicBool>,interrupts:Arc<AtomicUsize>,writer:Option<Arc<russh::ChannelWriteHalf<server::Msg>>>}
impl server::Server for Remote {type Handler=Self;fn new_client(&mut self,_:Option<std::net::SocketAddr>)->Self{Self{mode:String::new(),stop:Arc::new(AtomicBool::new(false)),interrupts:self.interrupts.clone(),writer:None}}}
impl server::Handler for Remote {
 type Error=russh::Error;
 async fn auth_password(&mut self,user:&str,password:&str)->Result<server::Auth,Self::Error>{self.mode=user.into();Ok(if password=="fixture"{server::Auth::Accept}else{server::Auth::reject()})}
 async fn channel_open_session(&mut self,channel:Channel<server::Msg>,_:&mut server::Session)->Result<bool,Self::Error>{let (_,writer)=channel.split();self.writer=Some(Arc::new(writer));Ok(true)}
 async fn shell_request(&mut self,id:ChannelId,session:&mut server::Session)->Result<(),Self::Error>{
  session.channel_success(id)?;
  if self.mode=="quiet"{session.data(id,b"HEALTHY\r\n".to_vec())?;return Ok(());}
  let mut writer=self.writer.take().unwrap().make_writer();let stop=self.stop.clone();let mode=self.mode.clone();
  tokio::spawn(async move{
   let data=match mode.as_str(){"long"=>vec![b'x';32768],"ansi"=>b"\x1b[31mRED\x1b[0m\r\n".repeat(2048),_=>b"1. menu item\r\n".repeat(2048)};
   let deadline=Instant::now()+Duration::from_secs(12);
   while !stop.load(Ordering::Relaxed)&&Instant::now()<deadline{if tokio::time::timeout(Duration::from_secs(12),writer.write_all(&data)).await.is_err(){break;}tokio::task::yield_now().await;}
   let _=tokio::time::timeout(Duration::from_secs(3),writer.write_all(b"\r\nRECOVERED\r\n")).await;
  });Ok(())
 }
 async fn data(&mut self,id:ChannelId,data:&[u8],session:&mut server::Session)->Result<(),Self::Error>{if data==[3]{self.stop.store(true,Ordering::Relaxed);self.interrupts.fetch_add(1,Ordering::Relaxed);session.data(id,b"INTERRUPTED\r\n".to_vec())?;}else{session.data(id,data.to_vec())?;}Ok(())}
}
struct Client {expected:russh::keys::ssh_key::PublicKey}
impl client::Handler for Client{type Error=russh::Error;async fn check_server_key(&mut self,key:&russh::keys::ssh_key::PublicKey)->Result<bool,Self::Error>{Ok(*key==self.expected)}}
#[derive(Clone)]struct Sink(Arc<Mutex<OutputBuffer>>);
#[async_trait::async_trait]impl ssh_flow::Output for Sink{async fn room(&self)->bool{self.0.lock().await.room()}async fn push(&self,b:&[u8])->Result<(),()>{self.0.lock().await.push(b)}}
async fn connect(address:std::net::SocketAddr,key:russh::keys::ssh_key::PublicKey,mode:&str)->(tokio::task::JoinHandle<String>,Arc<Mutex<OutputBuffer>>,Arc<Notify>,Arc<Notify>,mpsc::Sender<ssh_flow::SessionCommand>){
 let config=client::Config{channel_buffer_size:8,maximum_packet_size:32768,window_size:262144,..Default::default()};
 let mut session=client::connect(Arc::new(config),address,Client{expected:key}).await.unwrap();assert!(session.authenticate_password(mode,"fixture").await.unwrap().success());
 let mut channel=session.channel_open_session().await.unwrap();channel.request_shell(true).await.unwrap();
 let output=Arc::new(Mutex::new(OutputBuffer::default()));output.lock().await.ready=true;
 let sink=Sink(output.clone());let stop=Arc::new(Notify::new());let halt=stop.clone();let interrupt=Arc::new(Notify::new());let ctrl=interrupt.clone();let (tx,mut rx)=mpsc::channel(64);
 let task=tokio::spawn(async move{tokio::select!{biased;_=halt.notified()=>"cancelled".into(),result=ssh_flow::run(&mut channel,&mut rx,&session,sink,Duration::from_secs(20),ctrl)=>result}});
 (task,output,interrupt,stop,tx)
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]async fn real_ssh_flood_control_and_isolation(){
 tokio::time::timeout(Duration::from_secs(65),async{
 let key=russh::keys::PrivateKey::random(&mut rand::rng(),russh::keys::Algorithm::Ed25519).unwrap();let public=key.public_key().clone();
 let config=Arc::new(server::Config{keys:vec![key],auth_rejection_time:Duration::ZERO,auth_rejection_time_initial:Some(Duration::ZERO),..Default::default()});
 let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();let interrupts=Arc::new(AtomicUsize::new(0));let mut remote=Remote{mode:String::new(),stop:Arc::new(AtomicBool::new(false)),interrupts:interrupts.clone(),writer:None};
 let (shutdown_tx,shutdown_rx)=tokio::sync::oneshot::channel();let server_task=tokio::spawn(async move{let server=remote.run_on_socket(config,&listener);let _=shutdown_tx.send(server.handle());server.await});let shutdown=shutdown_rx.await.unwrap();
 for mode in ["lines","long","ansi"]{
  let (flood,buffer,ctrl,stop,_tx)=connect(address,public.clone(),mode).await;
  let (quiet,healthy,_quiet_ctrl,quiet_stop,quiet_tx)=connect(address,public.clone(),"quiet").await;
  let deadline=Instant::now()+Duration::from_secs(5);
  while buffer.lock().await.len()<CAPACITY-65536{assert!(Instant::now()<deadline,"flood never reached pressure");tokio::time::sleep(Duration::from_millis(5)).await;}
  assert!(buffer.lock().await.len()<=CAPACITY);
  // A second authenticated SSH connection must respond while first has NO consumer.
  healthy.lock().await.take();quiet_tx.send(ssh_flow::SessionCommand::Data(b"PROBE\r\n".to_vec())).await.unwrap();
  let deadline=Instant::now()+Duration::from_secs(2);let mut seen=Vec::new();
  while !seen.windows(5).any(|s|s==b"PROBE"){assert!(Instant::now()<deadline,"healthy session blocked");seen.extend(healthy.lock().await.take());tokio::time::sleep(Duration::from_millis(5)).await;}
  let before=interrupts.load(Ordering::Relaxed);ctrl.notify_one();
  // A normally scheduled UI continues consuming its bounded chunks.
  let deadline=Instant::now()+Duration::from_secs(2);
  while interrupts.load(Ordering::Relaxed)==before{assert!(Instant::now()<deadline,"Ctrl+C not delivered under output pressure");buffer.lock().await.take();tokio::time::sleep(Duration::from_millis(8)).await;}
  let deadline=Instant::now()+Duration::from_secs(5);let mut tail=Vec::new();
  while !tail.windows(9).any(|s|s==b"RECOVERED"){assert!(Instant::now()<deadline,"output failed to recover");tail.extend(buffer.lock().await.take());if tail.len()>65536{tail.drain(..tail.len()-65536);}tokio::time::sleep(Duration::from_millis(1)).await;}
  // Cancellation is independent of queued output and the sender queue.
  stop.notify_one();quiet_stop.notify_one();assert_eq!(tokio::time::timeout(Duration::from_secs(1),flood).await.unwrap().unwrap(),"cancelled");tokio::time::timeout(Duration::from_secs(1),quiet).await.unwrap().unwrap();
 }
 shutdown.shutdown("fixture complete".into());server_task.abort();let _=server_task.await;
 }).await.expect("bounded transport test deadline");
}
