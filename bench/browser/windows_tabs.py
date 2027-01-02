"""Windows Chromium live fixture. No native messaging, accounts or existing profiles."""
from pathlib import Path
import math,statistics
import tempfile, shutil, json, os, sys, time, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from playwright.sync_api import sync_playwright

class Fixture(BaseHTTPRequestHandler):
    def log_message(self,*args): pass
    def do_GET(self):
        self.send_response(200)
        self.send_header('Content-Type','text/html')
        self.end_headers()
        self.wfile.write(f"""<title>{self.path}</title><div id=pane style="overflow:auto;height:150px">
        <div style="height:600px">Resources</div>
        {''.join(f'<a href="data:text/plain,{i}" download="{i}.txt">Resource {i}</a><br>' for i in range(5))}
        </div><button onclick="this.textContent='done'">Run</button>""".encode())

def run(root, tmp, pw):
    ext=tmp/'extension'
    shutil.copytree(root/'extension',ext)
    manifest=ext/'manifest.json'
    m=json.loads(manifest.read_text())
    m.pop('key',None)
    m['permissions'].remove('nativeMessaging')
    manifest.write_text(json.dumps(m))
    js=ext/'background.js'
    js.write_text(js.read_text(encoding='utf8').split('// ---- connection to the native host')[0]+
      '\nglobalThis.test={listTabs,actRun,pageState,actCancel,METHODS};', encoding='utf8')
    exe=os.environ.get('FASTUSE_TEST_BROWSER',r'C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe')
    ctx=pw.chromium.launch_persistent_context(str(tmp/'profile'), executable_path=exe,headless=True,
        args=['--no-first-run','--disable-background-networking',f'--disable-extensions-except={ext}',f'--load-extension={ext}'])
    try:
        w=next(iter(ctx.service_workers),None) or ctx.wait_for_event('serviceworker',timeout=8000)
        ev=w.evaluate
        def call(p):
            return ev('async p=>{try{return await test.actRun(p)}catch(e){return {error:e.message}}}',p)
        def ids():return ev('async()=> (await chrome.tabs.query({})).map(t=>t.id)')
        def inventory(): return ev('()=>test.listTabs()')
        pages=[ctx.pages[0]]+[ctx.new_page() for _ in range(9)]
        for i,p in enumerate(pages): p.goto(origin+('/copy' if i<2 else f'/sentinel{i}'))
        if '--record' in sys.argv:
            return record(ctx,w,pages,ids,call)
        a,b,c,*_=ids()
        if '--jobs' in sys.argv:
            return jobs(w,pages,ids,call,tmp)
        close=lambda n:{'tool':'close_tab','tab':n}
        print('turn1',inventory(),call({'steps':[close(i) for i in range(1,5)]}))
        assert len(ids())==10 and not inventory()['tabs']
        if ev("()=>!!test.METHODS['act.closeOwned']"):
            assert ev("()=>test.pageState({}).then(r=>r.tabs.hidden)") == 10
            ev("([id,url])=>chrome.storage.session.set({sharedTabs:{[id]:url}})",[c,origin])
            assert not inventory()['tabs'][0]['owned']
            assert 'error' in call({'steps':[close(c)]}) and c in ids()
            ev("()=>chrome.storage.session.remove('sharedTabs')")
        print('fixture: desktop selection, Ctrl+W and repeated narration simulated; no OS input')
        ev('owned=>chrome.storage.session.set({owned,last:owned[0]})',[a,b])
        seen=inventory()
        if ev("()=>!!test.METHODS['act.closeOwned']"):
            assert ev("()=>test.METHODS['act.closeOwned']({steps:[{tool:'wait'}]}).then(()=>false,()=>true)")
            result=ev("p=>test.METHODS['act.closeOwned'](p)",{'steps':[close(b)]})
        else:result=call({'steps':[close(b)]})
        print('turn2',seen,result)
        print('survived',a in ids(),b in ids(),c in ids())
        assert a in ids() and b not in ids() and c in ids()
        assert 'error' in call({'steps':[close(b)]}) and a in ids()
        assert 'error' in call({'steps':[{'tool':'close_tab'}]})
        assert 'error' in call({'tab':a,'steps':[close(c)]})
        inventory()
        pages[0].reload()
        r=call({'steps':[close(a)]})
        assert (r.get('error') or r.get('failed')) and a in ids(),r
        inventory()
        print('last',call({'steps':[close(a)]}))
        assert a not in ids() and c in ids() and len(ids())==8
        popup=ctx.new_page()
        popup.goto(w.url.rsplit('/',1)[0]+'/popup.html')
        popup.set_default_timeout(4000)
        popup.click('#review')
        assert not popup.locator('input:checked').count() and popup.is_disabled('#confirm')
        popup.locator('input').first.check()
        pages[2].reload()
        popup.click('#confirm')
        popup.wait_for_function('document.querySelector("#notice").textContent.includes("changed")')
        assert c in ids()
        popup.click('#review')
        popup.locator('input').first.check()
        popup.click('#confirm')
        popup.wait_for_function('document.querySelector("#notice").textContent.includes("Closed")')
        assert c not in ids() and len(ids())==8
        print('popup stale and trusted confirmation passed')
    finally:ctx.close()


def jobs(w,pages,ids,call,tmp):
    ev=w.evaluate
    a,b,c,*_=ids()
    ev('owned=>chrome.storage.session.set({owned,last:owned[1]})',[a,b])
    result=call({'steps':[{'tool':'switch_tab','tab_index':0}]})
    print('first controlled',result.get('log'))
    assert str(a) in str(result.get('log')) and not result.get('failed')
    active=lambda:ev("async()=> (await chrome.tabs.query({active:true}))[0].id")
    focus=active()
    ev('([a,b])=>chrome.storage.session.set({tabScopes:{[a]:"left",[b]:"right"}})',[a,b])
    assert ev('()=>test.listTabs({session_id:"left"}).then(t=>t.tabs.map(x=>x.id))')==[a]
    assert ev('()=>test.listTabs({session_id:"right"}).then(t=>t.tabs.map(x=>x.id))')==[b]
    assert 'error' in call({'tab':b,'session_id':'left','steps':[{'tool':'wait','ms':10}]})
    def action(steps,req=None):
        p={'session_id':'left','tab':a,'observe':False,'steps':steps}
        if req:p['request_id']=req
        r=call(p)
        assert not r.get('failed') and not r.get('error'),r
        return r
    run=lambda step:action([step])
    result=run({'tool':'scroll','selector':'#pane','direction':'down','amount':420})
    assert pages[0].evaluate('pane.scrollTop>0 && window.scrollY===0'),result
    files=json.loads(run({'tool':'list_resources','selector':'#pane'})['extracted']['resources'])
    assert [f['filename'] for f in files[-2:]]==['3.txt','4.txt'],files
    for f in files[-2:]:
        with pages[0].expect_download(timeout=5000) as pending:
            run({'tool':'click','selector':f'a[download="{f["filename"]}"]'})
        d=pending.value
        assert d.suggested_filename==f['filename'] and not d.failure()
        path=tmp/f['filename']
        d.save_as(path)
        assert path.read_text()==f['filename'][0]
    print('nested pane and downloaded bytes verified')
    pages[0].evaluate("window.writes=0;document.querySelector('button').onclick=()=>window.writes++; void 0")
    for _ in range(2): action([{'tool':'click','selector':'button'}],'exactly-once')
    assert pages[0].evaluate('writes')==1,pages[0].evaluate('writes')
    print('same request dispatched once')
    duet='''async ([a,b,parallel,cancel])=>{
        const job=(id,session_id)=>test.actRun({tab:id,session_id,observe:false,
            steps:[{tool:'wait',ms:cancel?350:120},{tool:'click',selector:'button'}]});
        if(cancel)setTimeout(()=>test.actCancel({session_id:"left"}),100);
        const first=job(a,"left");
        if(!parallel)await first;
        const second=job(b,"right");
        return (await Promise.allSettled([first,second])).map(x=>x.status==="fulfilled"&&!x.value.failed);
    }'''
    assert ev(duet,[a,b,True,True])==[False,True]
    assert pages[0].evaluate('writes')==1 and pages[1].locator('button').inner_text()=='done'
    print('cancelled left, right survived')
    if 'deadline_ms' in (Path(sys.argv[1])/'extension/background.js').read_text('utf8'):
        r=call({'session_id':'left','tab':a,'deadline_ms':120,'steps':[{'tool':'wait','ms':450},{'tool':'click','selector':'button'}]})
        assert (r.get('failed') or r.get('error')) and pages[0].evaluate('writes')==1,r
        print('deadline stopped pending write')
    def bench(label,fn,n=10):
        ms=[]
        for _ in range(n+1):
            t=time.perf_counter()
            assert fn()
            ms.append(round((time.perf_counter()-t)*1000,2))
        warm=ms[1:]
        print(label,json.dumps(dict(first_ms=ms[0],n=n,median_ms=statistics.median(warm),p95_ms=sorted(warm)[math.ceil(n*.95)-1],warm_ms=warm)))
    bench('DOM',lambda:ev('a=>test.pageState({tab:a,session_id:"left"}).then(x=>x.tab.id)',a)==a)
    def verified():
        old=pages[0].evaluate('writes')
        run({'tool':'click','selector':'button'})
        return pages[0].evaluate('writes')==old+1
    bench('verified',verified)
    for flag in [False,True]:
        bench('parallel' if flag else 'serial',lambda:ev(duet,[a,b,flag,False])==[True,True])
    assert active()==focus and c in ids()
    print('active tab unchanged')
    # Substitute a loopback profile for GitHub. No external traffic or account.
    args={'session_id':'profile','steps':[{'tool':'new_tab','url':origin+'/github/profile'}],'request_id':'profile-once'}
    for _ in range(2):
        result=call(args)
        assert not result.get('error') and not result.get('failed'),result
    assert len(ids())==11 and active()==focus
    print('profile fixture opened once')


def record(ctx,w,pages,ids,call):
    """Capture only synthetic pages and the real popup. No desktop capture."""
    out=Path(sys.argv[sys.argv.index('--record')+1])
    out.mkdir(exist_ok=True,parents=True)
    for p in pages[3:]:p.close()
    a,b,c=ids()
    ev=w.evaluate
    popup=ctx.new_page()
    popup.set_viewport_size(dict(width=390,height=590))
    popup.goto(w.url.rsplit('/',1)[0]+'/popup.html')
    count=0
    def frames(page,n):
        nonlocal count
        for _ in range(n):
            t=time.perf_counter()
            page.screenshot(path=out/f'{count:03}.png')
            count+=1
            page.wait_for_timeout(max(1,100-(time.perf_counter()-t)*1000))
    popup.click('#review')
    frames(popup,12)
    popup.locator('input').nth(1).check()
    frames(popup,10)
    popup.click('#confirm')
    popup.wait_for_function('document.querySelector("#notice").textContent.includes("Closed")')
    assert a in ids() and b not in ids() and c in ids()
    frames(popup,10)
    popup.click('#review')
    frames(popup,8)
    ev('([a,c])=>chrome.storage.session.set({owned:[a,c],tabScopes:{[a]:"left",[c]:"right"}})',[a,c])
    view=ctx.new_page()
    view.set_viewport_size(dict(width=650,height=320))
    view.set_content("""<style>body{background:#101820;color:#d4e4ee;padding:25px;font:18px Segoe UI}
        div{padding:18px 0;border-bottom:1px solid #456}span{float:right;color:#82c3ff}
        small{color:#92a5ba}</style><small>FastUse - Live extension test / loopback only</small>
        <h2>Independent browser sessions</h2><div>Left - /copy <span id=l>Ready</span></div>
        <div>Right - /sentinel2 <span id=r>Ready</span></div>""")
    frames(view,6)
    ev("""([a,c])=>{
        globalThis.finished=[];
        for(const [tab,session_id,ms] of [[a,"left",1200],[c,"right",1800]]){
            test.actRun({tab,session_id,observe:false,steps:[{tool:"wait",ms},{tool:"click",selector:"button"}]}).then(r=>{if(!r.failed)finished.push(session_id)});
        }
    }""",[a,c])
    for _ in range(28):
        done=ev('()=>finished')
        for index,id,scope in [(0,'l','left'),(2,'r','right')]:
            state='Running'
            if scope in done and pages[index].locator('button').inner_text()=='done':state='Verified'
            view.evaluate('([id,state])=>document.getElementById(id).textContent=state',[id,state])
        frames(view,1)
    assert sorted(done)==['left','right'] and view.inner_text('body').count('Verified')==2
    print('recorded',count,'frames, selected copy removed and both jobs verified')

if __name__=='__main__':
    server=ThreadingHTTPServer(('127.0.0.1',0),Fixture)
    origin='http://127.0.0.1:'+str(server.server_port)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    with tempfile.TemporaryDirectory() as tmp,sync_playwright() as pw:
        run(Path(sys.argv[1] if len(sys.argv)>1 else '.').resolve(),Path(tmp),pw)
