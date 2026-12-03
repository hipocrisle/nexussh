"""Bounded real-Chromium/xterm stress; SSH transport is explicitly a fixture here."""
import json,pathlib,subprocess,time,urllib.request,os,signal
from playwright.sync_api import sync_playwright
root=pathlib.Path(__file__).resolve().parents[1]
def deadline_signal(*_):raise TimeoutError('Owned fixture deadline reached')
signal.signal(signal.SIGTERM,deadline_signal)
fixture=root/'desktop/.output-stress.html'
fixture.write_text('''<!doctype html><link rel="stylesheet" href="/node_modules/@xterm/xterm/css/xterm.css"><button id="switch">Switch tab</button><button id="interrupt">Ctrl+C</button><button id="close">Close overloaded tab</button><div id="one" style="width:900px;height:400px"></div><div id="two" style="width:900px;height:200px"></div><script type="module">
import {Terminal} from '@xterm/xterm';
import {TerminalOutputPump} from '/src/terminalOutputPump.ts';
import {TerminalInputQueue} from '/src/terminalInputQueue.ts';
window.InputQueue=TerminalInputQueue;
window.TerminalClass=Terminal;const term=new Terminal({cols:100,rows:24,scrollback:10000}),other=new Terminal({cols:100,rows:10,scrollback:1000});term.open(document.querySelector('#one'));other.open(document.querySelector('#two'));
let source=new Uint8Array(), mode='', stopped=false, queue=0,maxQueue=0,writes=0,active=0,maxActive=0,bytes=0,pressure=false,heartbeat=0,maxLag=0,last=performance.now(),switched=false,interrupted=false,closed=false;
const beat=setInterval(()=>{let now=performance.now();maxLag=Math.max(maxLag,now-last);last=now;heartbeat++;},20);
const producer=setInterval(()=>{if(!stopped){queue=Math.min(1048576,queue+65536);maxQueue=Math.max(maxQueue,queue)}},1);
const pump=new TerminalOutputPump(async()=>{let n=Math.min(queue,8192);queue-=n;let data=Array.from({length:n},(_,i)=>source[i%source.length]);return {data,closed:null,pending:queue}},(data,done)=>{active++;maxActive=Math.max(maxActive,active);term.write(data,()=>{active--;writes++;bytes+=data.length;done()})},()=>{},e=>{window.failure=String(e)},v=>pressure=v);
document.querySelector('#switch').onclick=()=>{switched=!switched;other.write('healthy session\\r\\n')};
document.querySelector('#interrupt').onclick=()=>{stopped=true;interrupted=true};
document.querySelector('#close').onclick=()=>{pump.stop();term.dispose();closed=true};
window.setMode=name=>{mode=name;source=new TextEncoder().encode(name==='ansi'?'\\x1b[31mRED\\x1b[0m\\r\\n':name==='long'?'x'.repeat(8192):name==='osc'?'\\x1b]0;'+ 'z'.repeat(8188):'menu item\\r\\n');};
window.stats=()=>({mode,maxQueue,maxActive,bytes,writes,heartbeat,maxLag,switched,interrupted,closed,pressure,queue,failure:window.failure??null,heap:performance.memory?.usedJSHeapSize??null});
window.setMode('lines');pump.start();window.ready=true;
</script>''')
process=subprocess.Popen(['npm','run','dev','--','--host','127.0.0.1'],cwd=root/'desktop',stdout=subprocess.DEVNULL,stderr=subprocess.STDOUT,start_new_session=True)
try:
    deadline=time.monotonic()+30
    while True:
        try:urllib.request.urlopen('http://127.0.0.1:1420/.output-stress.html',timeout=1);break
        except Exception:
            if time.monotonic()>deadline:raise
            time.sleep(.2)
    with sync_playwright() as p:
        browser=p.chromium.launch(args=['--js-flags=--expose-gc'])
        page=browser.new_page();page.goto('http://127.0.0.1:1420/.output-stress.html');page.wait_for_function('window.ready===true',timeout=15000)
        samples=[]
        for mode,seconds in [('lines',60),('long',30),('ansi',20),('osc',10)]:
            page.evaluate('(m)=>window.setMode(m)',mode)
            for i in range(seconds):
                page.wait_for_timeout(1000);page.locator('#switch').click(timeout=1500);samples.append(page.evaluate('window.stats()'))
        page.locator('#interrupt').click(timeout=1500)
        page.wait_for_function('window.stats().queue===0',timeout=15000)
        end=page.evaluate('window.stats()');assert end['maxActive']==1 and end['maxQueue']<=1048576 and end['maxLag']<1000 and end['bytes']>16*1024*1024 and all(s['heap'] is None or s['heap']<192*1024*1024 for s in samples) and not end['failure']
        assert end['interrupted'] and end['heartbeat']>100
        # UTF-8/ANSI state across one-byte writes, using real xterm.
        exact=page.evaluate('''async()=>{const t=new window.TerminalClass({cols:80,rows:24});const data=new TextEncoder().encode('\\x1b[32mПривет 世界\\x1b[0m');for(const byte of data)await new Promise(r=>t.write(new Uint8Array([byte]),r));const text=t.buffer.active.getLine(0).translateToString(true);t.dispose();return text}''')
        assert exact=='Привет 世界'
        input_ok=page.evaluate("""async()=>{let calls=0,total=0,max=0;const q=new window.InputQueue(async b=>{calls++;total+=b.length;max=Math.max(max,b.length)});await Promise.all(Array.from({length:1000},()=>q.enqueue(new Uint8Array([65]))));if(calls>=1000||total!==1000||max>8192)return false;const before=q.generation;q.cancel();if(q.generation!==before+1)return false;let failed=false;try{await q.enqueue(new Uint8Array(65537))}catch{failed=true}q.stop();return failed}""")
        assert input_ok
        page.locator('#close').click(timeout=1500);assert page.evaluate('window.stats().closed')
        browser.close()
        print(json.dumps({'real_chromium_xterm':True,'transport':'bounded_fixture_not_native_ssh','samples':samples,'final':end,'utf8_ansi_exact':True,'bounded_input_coalescer':True,'closed':True}))
finally:
    os.killpg(process.pid,signal.SIGTERM)
    try:process.wait(timeout=5)
    except subprocess.TimeoutExpired:os.killpg(process.pid,signal.SIGKILL);process.wait(timeout=5)
    fixture.unlink(missing_ok=True)
