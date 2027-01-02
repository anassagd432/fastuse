"""Windows Chromium live fixture. No native messaging, accounts or existing profiles."""
from pathlib import Path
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
      '\nglobalThis.test={listTabs,actRun,pageState,actCancel};', encoding='utf8')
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
        a,b,c,*_=ids()
        close=lambda n:{'tool':'close_tab','tab':n}
        print('turn1',inventory(),call({'steps':[close(i) for i in range(1,5)]}))
        assert len(ids())==10 and not inventory()['tabs']
        print('fixture: desktop selection, Ctrl+W and repeated narration simulated; no OS input')
        ev('owned=>chrome.storage.session.set({owned,last:owned[0]})',[a,b])
        print('turn2',inventory(),call({'steps':[close(b)]}))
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

if __name__=='__main__':
    server=ThreadingHTTPServer(('127.0.0.1',0),Fixture)
    origin='http://127.0.0.1:'+str(server.server_port)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    with tempfile.TemporaryDirectory() as tmp,sync_playwright() as pw:
        run(Path(sys.argv[1] if len(sys.argv)>1 else '.').resolve(),Path(tmp),pw)
