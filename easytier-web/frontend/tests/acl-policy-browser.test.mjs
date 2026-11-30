import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createRequire } from 'node:module';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';
const frontend = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(import.meta.url);
const esbuild = createRequire(require.resolve('vite'))('esbuild');
test('ACL editor validates and saves client-specific IPv4/IPv6 and port restrictions', { timeout: 60000 }, async context => {
    const directory = await mkdtemp(join(tmpdir(), 'et-acl-ui-'));
    context.after(() => rm(directory, { recursive: true, force: true }));
    const fixture = `import React from 'react';import{createRoot}from'react-dom/client';
    import{AclPolicyPanel}from'./src/components/AclPolicyPanel';import{NoticeProvider}from'./src/components/ui';import{i18nReady}from'./src/lib/i18n';
    let policy={default_action:'allow',rules:[]};window.__SAVES__=[];
    const api={get_network_acl_policy:async()=>({policy:structuredClone(policy)}),update_network_acl_policy:async(_,next)=>{policy=structuredClone(next);window.__SAVES__.push(policy);return{policy}}};
    i18nReady.then(()=>createRoot(document.getElementById('root')).render(<React.Suspense fallback="Loading"><NoticeProvider><AclPolicyPanel api={api} networkId="fixture" members={[{member_id:'00000000-0000-4000-8000-000000000001',device_id:'client',alias:'Client',proxy_cidrs:[]}]} onChanged={()=>{}}/></NoticeProvider></React.Suspense>));`;
    const outfile = join(directory, 'fixture.js');
    await esbuild.build({ stdin: { contents: fixture, resolveDir: frontend, loader: 'tsx' }, outfile, bundle: true, platform: 'browser', format: 'esm', jsx: 'automatic', loader: { '.svg': 'dataurl' }, logLevel: 'silent' });
    const bundle = await readFile(outfile);
    const server = createServer(async (request, response) => {
        try {
            const path = new URL(request.url, 'http://127.0.0.1').pathname;
            if (path === '/fixture.js') { response.setHeader('content-type', 'text/javascript'); response.end(bundle); }
            else if (path === '/style.css') { response.setHeader('content-type', 'text/css'); response.end(await readFile(join(frontend, 'src/style.css'))); }
            else if (path.startsWith('/locales/')) { response.setHeader('content-type', 'application/json'); response.end(await readFile(join(frontend, 'public', path))); }
            else if (path === '/') { response.setHeader('content-type', 'text/html'); response.end('<html><head><link rel="stylesheet" href="/style.css"></head><body><div id="root"></div><script type="module" src="/fixture.js"></script></body></html>'); }
            else response.writeHead(404).end();
        } catch { response.writeHead(404).end(); }
    });
    await new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
    context.after(() => new Promise(resolve => { server.closeAllConnections(); server.close(resolve); }));
    const browser = await chromium.launch({ executablePath: process.env.ET_CHROMIUM_PATH || undefined, headless: true, args: ['--no-sandbox'] });
    context.after(() => browser.close());
    const page = await browser.newPage(); page.setDefaultTimeout(7000);
    const errors = []; page.on('pageerror', error => errors.push(error.message));
    await page.goto(`http://127.0.0.1:${server.address().port}`);
    await page.getByLabel('Client 默认策略', { exact: true }).selectOption('deny');
    await page.getByRole('button', { name: '添加规则', exact: true }).first().click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('规则名称', { exact: true }).fill('Client access');
    await dialog.getByLabel('来源 1 类型').selectOption('member');
    await dialog.getByLabel('目标 1 类型').selectOption('address');
    await dialog.getByLabel('目标 1 目标网段').fill('999.1.2.3');
    await dialog.getByLabel('协议 1', { exact: true }).selectOption('tcp');
    await dialog.getByLabel('协议 1 端口').fill('443, 8000-8010');
    await dialog.getByRole('button', { name: '保存到规则列表' }).click();
    await dialog.getByText('请输入有效的 IPv4、IPv6 地址或网段。', { exact: true }).waitFor();
    await dialog.getByLabel('目标 1 目标网段').fill('192.168.1.10, fd00::9, 10.90.0.0/24');
    await dialog.getByLabel('协议 1 端口').fill('65536');
    await dialog.getByRole('button', { name: '保存到规则列表' }).click();
    assert.equal(await dialog.count(), 1);
    await dialog.getByLabel('协议 1 端口').fill('443, 8000-8010');
    await dialog.getByRole('button', { name: '保存到规则列表' }).click();
    await page.getByRole('button', { name: '保存并下发', exact: true }).click();
    await page.waitForFunction(() => window.__SAVES__.length === 1);
    const saved = await page.evaluate(() => window.__SAVES__[0]);
    assert.equal(saved.default_action, 'allow');
    assert.deepEqual(saved.member_defaults, { '00000000-0000-4000-8000-000000000001': 'deny' });
    assert.equal(saved.rules[0].sources[0].type, 'member');
    assert.equal(saved.rules[0].destinations[0].type, 'address');
    assert.equal(saved.rules[0].destinations[0].cidrs[0], '192.168.1.10/32');
    assert.match(saved.rules[0].destinations[0].cidrs[1], /^fd00:.*9\/128$/);
    assert.equal(saved.rules[0].destinations[0].cidrs[2], '10.90.0.0/24');
    assert.deepEqual(saved.rules[0].protocols[0].ports, ['443', '8000-8010']);
    await page.getByRole('button', { name: '编辑', exact: true }).click();
    assert.match(await dialog.getByLabel('目标 1 目标网段').inputValue(), /192\.168\.1\.10\/32/);
    await dialog.getByRole('button', { name: '取消', exact: true }).click();
    assert.equal(await page.getByLabel('Client 默认策略', { exact: true }).inputValue(), 'deny');
    await page.getByLabel('Client 默认策略', { exact: true }).selectOption('inherit');
    await page.getByRole('button', { name: '保存并下发', exact: true }).click();
    await page.waitForFunction(() => window.__SAVES__.length === 2);
    assert.equal(await page.evaluate(() => window.__SAVES__[1].member_defaults), undefined);
    assert.deepEqual(errors, []);
});
