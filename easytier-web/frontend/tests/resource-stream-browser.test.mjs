import assert from 'node:assert/strict';
import {test} from 'node:test';
import {createRequire} from 'node:module';
import {mkdtemp,readFile,rm} from 'node:fs/promises';
import {createServer} from 'node:http';
import {tmpdir} from 'node:os';
import {dirname,join,resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {chromium} from 'playwright';
const frontend=resolve(dirname(fileURLToPath(import.meta.url)),'..');
const require=createRequire(import.meta.url);const esbuild=createRequire(require.resolve('vite'))('esbuild');
test('resource stream tolerates clock skew, retains readings during stalls, reconnects and stops after revocation', {timeout:60000}, async context=>{
 const dir=await mkdtemp(join(tmpdir(),'et-resource-stream-'));context.after(()=>rm(dir,{recursive:true,force:true}));
 await esbuild.build({stdin:{contents:`import React from'react';import{createRoot}from'react-dom/client';import{ServerResources}from'./src/components/HostResources';import ApiClient from'./src/lib/api';import{i18nReady}from'./src/lib/i18n';i18nReady.then(()=>createRoot(document.getElementById('root')).render(<ServerResources api={new ApiClient('')}/>));`,resolveDir:frontend,loader:'tsx'},outfile:join(dir,'app.js'),bundle:true,platform:'browser',format:'esm',jsx:'automatic',loader:{'.svg':'dataurl'},logLevel:'silent'});
 const bundle=await readFile(join(dir,'app.js'));let reads=0,connections=0,revoked=false;const clients=new Set();
 const sample=cpu=>({server_time_unix_ms:Date.now(),host_resources_supported:true,host_resources:{sampled_at_unix_ms:String(Date.now()),cpu_usage_percent:cpu,memory_total_bytes:'8589934592',memory_available_bytes:'4294967296',process_rss_bytes:'104857600',disks:[]}});
 const server=createServer(async(req,res)=>{
  const path=new URL(req.url,'http://local').pathname;
  if(path==='/'){res.setHeader('content-type','text/html');res.end('<html><body><div id="root"></div><script type="module" src="/app.js"></script></body></html>');}
  else if(path==='/app.js'){res.setHeader('content-type','application/javascript');res.end(bundle);}
  else if(path.startsWith('/locales/')){res.setHeader('content-type','application/json');res.end(await readFile(join(frontend,'public',path)));}
  else if(path==='/api/v1/server/resources'){reads++;res.setHeader('content-type','application/json');res.end(JSON.stringify(sample(33)));}
  else if(path==='/api/v1/server/resources/events'){
   connections++;assert.match(req.headers.cookie??'',/preview-session=valid/);clients.add(res);res.writeHead(200,{'content-type':'text/event-stream','cache-control':'no-store'});res.write('event: resources\ndata: '+JSON.stringify(sample(connections===1?44:77))+'\n\n');
   const timer=setTimeout(()=>{if(connections===1)res.end();},100);req.on('close',()=>{clearTimeout(timer);clients.delete(res);});
  }else{res.writeHead(404).end();}
 });
 await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));context.after(()=>{server.closeAllConnections();return new Promise(resolve=>server.close(resolve));});
 const browser=await chromium.launch({headless:true,args:['--no-sandbox']});context.after(()=>browser.close());const page=await browser.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));const base='http://127.0.0.1:'+server.address().port;
 await page.addInitScript(()=>{const originalNow=Date.now.bind(Date);window.__wallOffset=3600000;Date.now=()=>originalNow()+window.__wallOffset;});
 await page.context().addCookies([{name:'preview-session',value:'valid',url:base}]);await page.goto(base);await page.getByTestId('host-cpu').getByText('77.0%',{exact:true}).waitFor({timeout:10000});
 await page.waitForTimeout(10500);assert.equal(reads,1,'no periodic resource GETs');assert.equal(connections,2,'native SSE reconnects once');assert.equal(await page.locator('.sample-note').count(),0);
 assert.match(await page.getByTestId('host-cpu').textContent(),/77\.0%/,'a fast browser clock must not expire fresh data');
 await page.evaluate(()=>{window.__wallOffset=-7200000;});
 const send=value=>{for(const client of clients)client.write('event: resources\ndata: '+JSON.stringify(value)+'\n\n');};
 send(sample(78));await page.getByTestId('host-cpu').getByText('78.0%',{exact:true}).waitFor();
 const stale=sample(79);stale.host_resources.sampled_at_unix_ms=String(Date.now()-16000);
 send(stale);await page.getByTestId('host-cpu').getByText('79.0%',{exact:true}).waitFor();
 assert.equal(await page.getByTestId('host-resources').getAttribute('data-stale'),'true');
 assert.equal(await page.locator('.server-resources .alert.warning').count(),0);
 send(sample(80));await page.getByTestId('host-cpu').getByText('80.0%',{exact:true}).waitFor();
 await page.waitForTimeout(16200);assert.match(await page.getByTestId('host-cpu').textContent(),/80\.0%/);
 assert.equal(await page.locator('.server-resources .alert.warning').count(),0);
 assert.equal(await page.getByTestId('host-resources').getAttribute('data-stale'),'true');
 await page.getByTestId('host-cpu').getByText('77.0%',{exact:true}).waitFor({timeout:10000});
 assert.equal(reads,1,'watchdog reconnects SSE without additional resource GETs');assert.equal(connections,3,'silent stream is replaced once');
 assert.equal(await page.getByTestId('host-resources').getAttribute('data-stale'),null);
 assert.equal(await page.locator('.server-resources .alert.warning').count(),0);
 send(sample(81));await page.getByTestId('host-cpu').getByText('81.0%',{exact:true}).waitFor();
 revoked=true;for(const client of clients)client.write('event: authorization_lost\ndata: {}\n\n');await page.locator('.server-resources').waitFor({state:'detached'});await page.waitForTimeout(1000);assert.equal(connections,3);assert.deepEqual(errors,[]);
});
