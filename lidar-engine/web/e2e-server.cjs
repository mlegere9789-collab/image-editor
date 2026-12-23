// Browser test of server mode: real `lidar serve` process, real Chromium, UI-driven login/upload/results.
const { chromium } = require('playwright');
const { execFileSync, spawn } = require('child_process');
const fs = require('fs'), os = require('os'), path = require('path');
const [,, file] = process.argv;
const bin = path.join(__dirname, '..', 'target', 'release', 'lidar');
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lidar-e2e-'));
const store = path.join(tmp, 'accounts.json');
const out = execFileSync(bin, ['accounts', '--store', store, 'init']).toString();
const pw = (u) => out.split(`username: ${u}\n`)[1].split('password: ')[1].split('\n')[0];
const port = 18000 + Math.floor(Math.random() * 1000);
const srv = spawn(bin, ['serve', '--addr', `127.0.0.1:${port}`, '--data', path.join(tmp, 'data'), '--accounts', store, '--static-dir', __dirname], { stdio: ['ignore', 'inherit', 'inherit'] });
(async () => {
  await new Promise(r => setTimeout(r, 800));
  const browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1200, height: 1500 } });
  const problems = [];
  page.on('pageerror', e => problems.push('pageerror: ' + e.message));
  page.on('console', m => (m.type() === 'error') && problems.push('console: ' + m.text()));
  await page.goto(`http://127.0.0.1:${port}/`);
  // wrong password first
  await page.fill('#u', 'testlogin'); await page.fill('#p', 'wrong-password'); await page.click('#loginBtn');
  await page.waitForFunction(() => document.getElementById('loginErr').textContent.length > 0);
  console.log('bad login message:', await page.textContent('#loginErr'));
  await page.fill('#p', pw('testlogin')); await page.click('#loginBtn');
  await page.waitForSelector('#appPanel:not(.hidden)');
  console.log('signed in as:', await page.textContent('#who'));
  console.log('limits:', await page.textContent('#limits'));
  console.log('admin panel visible to tester?', await page.isVisible('#adminPanel'));
  await page.setInputFiles('#file', file);
  await page.check('.layer[value=hillshade]'); await page.check('.layer[value=slope]'); await page.check('#contours');
  await page.selectOption('#detail', 'medium');
  const t0 = Date.now();
  await page.click('#go');
  await page.waitForSelector('#results figure', { timeout: 240000 });
  await page.waitForFunction(() => document.getElementById('status').textContent.startsWith('Done'), null, { timeout: 60000 });
  const imgs = await page.$$eval('#results img', els => els.map(i => ({ name: i.alt, ok: i.complete && i.naturalWidth > 0, w: i.naturalWidth, h: i.naturalHeight })));
  console.log(`done in ${((Date.now() - t0) / 1000).toFixed(1)}s:`, JSON.stringify(imgs));
  console.log('error box:', JSON.stringify(await page.textContent('#err')));
  await page.screenshot({ path: process.env.SHOT || path.join(tmp, 'server_page.png'), fullPage: false });
  console.log('page problems:', problems.length ? problems : 'none (strict CSP held)');
  // admin login in a fresh context: admin panel appears, tester can't see it
  const p2 = await browser.newPage();
  await p2.goto(`http://127.0.0.1:${port}/`); await p2.fill('#u', 'admin'); await p2.fill('#p', pw('admin')); await p2.click('#loginBtn');
  await p2.waitForSelector('#appPanel:not(.hidden)'); await p2.waitForSelector('#users tr td');
  console.log('admin sees users:', (await p2.$$eval('#users tr td:first-child', t => t.map(x => x.textContent))).join(', '));
  await browser.close(); srv.kill('SIGKILL'); fs.rmSync(tmp, { recursive: true, force: true });
})().catch(e => { console.error('E2E FAILED:', e.message); srv.kill('SIGKILL'); process.exit(1); });
