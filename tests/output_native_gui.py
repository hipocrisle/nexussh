"""Disposable Linux runner only: real app + real SSH + actual terminal UI."""
import json,os,pathlib,socket,subprocess,threading,time,signal,sys,shutil,urllib.request
from selenium.webdriver.common.action_chains import ActionChains
import paramiko,psutil
from selenium import webdriver
from selenium.webdriver.common.by import By
from selenium.webdriver.common.keys import Keys
from selenium.webdriver.support.ui import WebDriverWait
ROOT=pathlib.Path(__file__).resolve().parents[1]
def deadline_signal(*_):raise TimeoutError('Owned fixture deadline reached')
signal.signal(signal.SIGTERM,deadline_signal)
assert os.environ.get('GITHUB_ACTIONS')=='true'
stop=threading.Event();connections=[];threads=[];children=[];clients=[];interrupted=threading.Event();report={'native_app':False,'real_ssh':False,'passed':False}
events=[]
key=paramiko.RSAKey.generate(2048)
class Remote(paramiko.ServerInterface):
 def __init__(self):self.ready=threading.Event();self.name='';self.halt=threading.Event()
 def check_auth_password(self,user,password):self.name=user;events.append({'event':'auth','user':user,'password_matches':password=='fixture'});return paramiko.AUTH_SUCCESSFUL if password=='fixture' else paramiko.AUTH_FAILED
 def get_allowed_auths(self,user):return 'password'
 def check_channel_request(self,kind,id):return paramiko.OPEN_SUCCEEDED if kind=='session' else paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED
 def check_channel_pty_request(self,*args):events.append({'event':'pty'});return True
 def check_channel_shell_request(self,channel):events.append({'event':'shell'});self.ready.set();return True
 def check_channel_window_change_request(self,*args):return True

def serve(sock):
 transport=paramiko.Transport(sock);connections.append(transport);remote=Remote()
 try:
  transport.add_server_key(key);transport.start_server(server=remote);channel=transport.accept(8)
  if channel is None or not remote.ready.wait(8):return
  channel.settimeout(.2)
  def receive():
   while not stop.is_set() and transport.is_active():
    try:
     data=channel.recv(8192)
     if not data:return
     if b'\x03' in data:
      remote.halt.set()
      if remote.name=='flood':interrupted.set()
      channel.sendall(b'\r\nRECOVERED\r\n')
     else:channel.sendall(data)
    except socket.timeout:continue
    except Exception:return
  reader=threading.Thread(target=receive,daemon=True);reader.start();threads.append(reader)
  channel.sendall(b'READY\r\n')
  if remote.name=='flood':
   until=time.monotonic()+70
   payload=b'menu item\r\n'*512
   while not remote.halt.is_set() and not stop.is_set() and time.monotonic()<until:
    try:channel.sendall(payload)
    except socket.timeout:continue
  while not stop.wait(.1) and transport.is_active():pass
 except Exception as e:events.append({'event':'server_error','type':type(e).__name__})
 finally:transport.close()
listener=socket.socket();listener.bind(('127.0.0.1',0));listener.listen();listener.settimeout(.2);port=listener.getsockname()[1]
def accept():
 while not stop.is_set():
  try:c,_=listener.accept()
  except socket.timeout:continue
  except OSError:return
  t=threading.Thread(target=serve,args=(c,),daemon=True);threads.append(t);t.start()
threading.Thread(target=accept,daemon=True).start()

def launch(cmd,cwd=None):
 if sys.platform=='win32' and cmd[0]=='npm':cmd=[os.environ.get('COMSPEC','cmd.exe'),'/d','/c',*cmd]
 label='driver' if 'tauri-driver' in str(cmd[0]) else 'vite' if 'npm' in cmd else 'app';log=open('native-'+label+'.log','wb');p=subprocess.Popen(cmd,cwd=cwd,stdout=log,stderr=subprocess.STDOUT,**({'creationflags':subprocess.CREATE_NEW_PROCESS_GROUP} if sys.platform=='win32' else {'start_new_session':True}));log.close();children.append(p);return p

def wait_element(driver,css,timeout=12):
 return WebDriverWait(driver,timeout).until(lambda d:next((e for e in d.find_elements(By.CSS_SELECTOR,css) if e.is_displayed()),None))

def screen(driver,id):
 return driver.execute_script("const root=[...document.querySelectorAll('[data-session-id]')].find(e=>e.dataset.sessionId===arguments[0]);return [...(root?.querySelectorAll('.xterm-rows > div')??[])].map(e=>e.textContent).join(String.fromCharCode(10)).replaceAll(String.fromCharCode(160),' ')",id)

def connect(driver,name):
 wait_element(driver,'button[title="New tab — Ctrl+T"]').click()
 field=wait_element(driver,'input[placeholder*="IP"],input[placeholder*="host or"]');field.send_keys('127.0.0.1');port_field=wait_element(driver,'input[inputmode="numeric"]');port_field.clear();port_field.send_keys(str(port));field.send_keys(Keys.ENTER)
 login=wait_element(driver,'input[placeholder="логин"],input[placeholder="login"]');login.send_keys(name)
 password=wait_element(driver,'input[type="password"]');password.send_keys('fixture');time.sleep(.1)
 buttons=[b for b in driver.find_elements(By.CSS_SELECTOR,'button') if b.is_displayed() and b.text.strip() in ('Connect','Подключить')]
 assert buttons;buttons[-1].click()
 # First connection follows the application's real TOFU confirmation.
 deadline=time.monotonic()+20
 while time.monotonic()<deadline:
  for button in driver.find_elements(By.CSS_SELECTOR,'button'):
   if button.is_displayed() and button.text.strip() in ('Принять ключ','Accept key'):button.click()
  wrappers=driver.execute_script("return [...document.querySelectorAll('[data-session-id]')].filter(e=>e.getBoundingClientRect().width>0).map(e=>e.dataset.sessionId)")
  if wrappers:
   owner=wrappers[-1]
   text=screen(driver,owner)
   if ('menu item' if name=='flood' else 'READY') in text:return owner
  time.sleep(.2)
 raise AssertionError('Native SSH terminal did not receive READY')

driver=None;policy=None;edge_service=None
try:
 launch(['npm','run','preview','--','--host','127.0.0.1','--port','1420','--strictPort'],ROOT/'desktop')
 suffix='.exe' if sys.platform=='win32' else ''
 executable=(ROOT/'.native-owned'/('nexussh'+suffix)) if (ROOT/'.native-owned').exists() else ROOT/('desktop/src-tauri/target/debug/nexussh'+suffix)
 if sys.platform=='win32':
  from windows_owned_inspector import OwnedInspectorPolicy,windows_token_elevated
  from selenium.webdriver.edge.service import Service
  reserve=socket.socket();reserve.bind(('127.0.0.1',0));inspector=reserve.getsockname()[1];reserve.close()
  policy=OwnedInspectorPolicy(executable.name,inspector,windows_token_elevated());policy.apply()
  launch([str(executable)])
  opener=urllib.request.build_opener(urllib.request.ProxyHandler({}));deadline=time.monotonic()+20
  while True:
   try:
    with opener.open('http://127.0.0.1:'+str(inspector)+'/json/version',timeout=1) as response:json.load(response)
    break
   except Exception:
    if time.monotonic()>deadline:raise
    time.sleep(.2)
  options=webdriver.EdgeOptions();options.use_webview=True;options.debugger_address='127.0.0.1:'+str(inspector)
  edge_service=Service(executable_path=shutil.which('msedgedriver'));driver=webdriver.Edge(service=edge_service,options=options)
 else:
  launch(['tauri-driver','--port','4444']);time.sleep(3)
  options=webdriver.EdgeOptions();options.set_capability('tauri:options',{'application':str(executable)});options.set_capability('browserName','wry')
  driver=webdriver.Remote('http://127.0.0.1:4444',options=options)
 driver.command_executor._client_config.timeout=5
 driver.set_script_timeout(3)
 if sys.platform!='win32':driver.set_window_rect(width=1280,height=900)
 report['native_app']=True
 wait_element(driver,'button[title="New tab — Ctrl+T"]',30)
 flood_id=connect(driver,'flood');time.sleep(2)
 quiet_id=connect(driver,'quiet');report['real_ssh']=len(connections)>=2
 assert quiet_id!=flood_id
 wait_element(driver,'.xterm-screen').click();ActionChains(driver).send_keys('healthy-probe',Keys.ENTER).perform()
 WebDriverWait(driver,3).until(lambda d:'healthy-probe' in screen(d,quiet_id))
 report['healthy_session_echo']=True
 report['memory_samples']=[]
 report['cpu_samples']=[]
 sample_start=time.monotonic()
 for _ in range(8):
  processes=[]
  for parent in children:
   try:processes+=[psutil.Process(parent.pid)]+psutil.Process(parent.pid).children(recursive=True)
   except psutil.Error:pass
  pss=0;cpu=0
  app_roots=[p for p in processes if p.name().lower() in ('nexussh','nexussh.exe')]
  owned=[]
  for app in app_roots:owned+=app.children(recursive=True)+[app]
  for process in owned:
   try:
    pss+=getattr(process.memory_full_info(),'pss',process.memory_info().rss)
    times=process.cpu_times();cpu+=times.user+times.system
   except psutil.Error:pass
  report['memory_samples'].append(pss)
  report['cpu_samples'].append(cpu)
  assert pss<1024*1024*1024
  time.sleep(1)
 report['cpu_sample_wall_seconds']=time.monotonic()-sample_start
 # Both UI controls and native read-only commands must respond under flood.
 began=time.monotonic();
 result=driver.execute_async_script("const done=arguments[0];window.__TAURI_INTERNALS__.invoke('ssh_resize',{sessionId:'missing-fixture',cols:80,rows:24}).then(()=>done(true),()=>done(true))")
 report['control_roundtrip_ms']=round((time.monotonic()-began)*1000);assert result and report['control_roundtrip_ms']<1500
 # Switch back to first tab using actual app hotkeys, then interrupt the real PTY stream.
 driver.find_elements(By.CSS_SELECTOR,'button[data-tab-id]')[0].click()
 wait_element(driver,'.xterm-screen').click();ActionChains(driver).key_down(Keys.CONTROL).send_keys('c').key_up(Keys.CONTROL).perform()
 assert interrupted.wait(3),'actual Ctrl+C did not reach SSH server'
 report['ctrl_c_delivered']=True
 # Resume normal command input after the flow subsides.
 ActionChains(driver).send_keys('echo-probe',Keys.ENTER).perform();time.sleep(2)
 WebDriverWait(driver,8).until(lambda d:'echo-probe' in screen(d,flood_id))
 report['post_interrupt_echo_verified']=True
 # A fresh flood is closed while it is actually producing output.
 third_id=connect(driver,'flood');assert third_id not in (flood_id,quiet_id)
 time.sleep(1)
 before=len(driver.find_elements(By.CSS_SELECTOR,'[data-session-id]'))
 began=time.monotonic();driver.find_element(By.CSS_SELECTOR,'button[data-tab-id][data-active] > svg:last-child').click()
 WebDriverWait(driver,2).until(lambda d:len(d.find_elements(By.CSS_SELECTOR,'[data-session-id]'))==before-1)
 report['tab_close_roundtrip_ms']=round((time.monotonic()-began)*1000)
 report['other_tab_alive']='healthy-probe' in screen(driver,quiet_id)
 assert report['other_tab_alive']
 # Close the app during another real flood, through the normal confirmation.
 connect(driver,'flood');time.sleep(1)
 processes=[]
 for parent in children:
  try:processes+=[psutil.Process(parent.pid)]+psutil.Process(parent.pid).children(recursive=True)
  except psutil.Error:pass
 apps=[p for p in processes if p.name().lower() in ('nexussh','nexussh.exe')];assert apps
 began=time.monotonic()
 driver.execute_script("void window.__TAURI_INTERNALS__.invoke('plugin:window|close',{label:'main'})")
 time.sleep(.5)
 for button in driver.find_elements(By.CSS_SELECTOR,'.nx-scrim button'):
  if button.text.strip() in ('OK','Закрыть','Close','Да','Yes','Подтвердить','Confirm'):
   try:button.click()
   except Exception:pass
   break
 deadline=time.monotonic()+4
 def alive(p):
  try:return p.is_running() and p.status()!=psutil.STATUS_ZOMBIE
  except psutil.NoSuchProcess:return False
 while any(alive(p) for p in apps):
  assert time.monotonic()<deadline,'application did not exit under flood'
  time.sleep(.1)
 report['app_exit_ms']=round((time.monotonic()-began)*1000)
 report['passed']=True
 print(json.dumps(report))
finally:
 if driver and not report['passed']:
  try:report['diagnostic']=driver.execute_script("return {origin:location.origin,body:document.body.innerText.slice(-6000),terminals:[...document.querySelectorAll('[data-session-id]')].map(e=>({id:e.dataset.sessionId,width:e.getBoundingClientRect().width,height:e.getBoundingClientRect().height})),inputs:[...document.querySelectorAll('input')].map(e=>({type:e.type,placeholder:e.placeholder,width:e.getBoundingClientRect().width})),modal:[...document.querySelectorAll('.nx-scrim')].map(e=>e.innerText.slice(0,1500))}")
  except Exception:pass
 stop.set();listener.close()
 for transport in connections:transport.close()
 if driver:
  try:driver.quit()
  except Exception:pass
 for p in reversed(children):
  try:
   owned=psutil.Process(p.pid).children(recursive=True)+[psutil.Process(p.pid)]
   for process in reversed(owned):
    try:process.terminate()
    except psutil.NoSuchProcess:pass
   _,alive=psutil.wait_procs(owned,timeout=3)
   for process in alive:
    try:process.kill()
    except psutil.NoSuchProcess:pass
   psutil.wait_procs(alive,timeout=3)
  except psutil.NoSuchProcess:pass
 for t in threads:t.join(timeout=.2)
 if edge_service:edge_service.stop()
 if policy:
  policy.restore();report['inspector_policy_restored']=not policy.applied
 report['remote_events']=events[-64:]
 report['cleanup_completed']=all(p.poll() is not None for p in children)
 report['passed']=report['passed'] and report['cleanup_completed']
 pathlib.Path('native-output-receipt.json').write_text(json.dumps(report))
