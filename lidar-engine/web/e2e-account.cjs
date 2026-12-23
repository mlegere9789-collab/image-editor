// Browser test of the account lifecycle: sign up -> verify -> forgot password -> reset link -> sign in -> change password -> delete.
const { chromium } = require('playwright');
const { execFileSync, spawn } = require('child_process');
const fs = require('fs'), os = require('os'), path = require('path');
const bin = path.join(__dirname, '..', 'target', 'release', 'lidar');
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lidar-e2e-acct-'));
const store = path.join(tmp, 'accounts.json');
execFileSync(bin, ['accounts', '--store', store, 'init']);
const port = 18000 + Math.floor(Math.random() * 1000);
const base = `http://127.0.0.1:${port}`;
const srv = spawn(bin, ['serve', '--addr', `127.0.0.1:${port}`, '--data', path.join(tmp, 'data'), '--accounts', store, '--static-dir', path.join(__dirname), '--open-signup', '--base-url', base], { stdio: 'ignore' });
const outbox = () => { const d = path.join(tmp, 'data', 'outbox'); return fs.existsSync(d) ? fs.readdirSync(d).sort().map(f => fs.readFileSync(path.join(d, f), 'utf8')) : []; };
const linkIn = (mail, key) => mail.split(key + '=')[1].split(/\s/)[0];
let failed = false; const ok = (c, m) => { console.log((c ? 'PASS ' : 'FAIL ') + m); if (!c) failed = true; };
(async () => {
  await new Promise(r => setTimeout(r, 800));
  const browser = await chromium.launch(); const page = await browser.newPage();
  const problems = []; page.on('pageerror', e => problems.push(e.message)); page.on('console', m => m.type() === 'error' && !/40[0-9]|429/.test(m.text()) && problems.push(m.text()));
  page.on('dialog', d => d.accept());
  const text = (id) => page.textContent('#' + id);
  await page.goto(base + '/app.html');
  await page.click('#showSignup');
  await page.fill('#su_email', 'zoe@example.org'); await page.fill('#su_user', 'zoe'); await page.fill('#su_pw', 'first-long-passphrase'); await page.check('#su_terms'); await page.click('#signupBtn');
  await page.waitForFunction(() => document.getElementById('signupMsg').textContent.includes('check your email'));
  await page.goto(base + '/app.html?verify=' + linkIn(outbox()[0], 'verify'));
  await page.waitForFunction(() => document.getElementById('verifyMsg').textContent.includes('Email confirmed'));
  ok(true, 'signed up and verified through the UI');
  // forgot password
  await page.goto(base + '/app.html'); await page.click('#showForgot');
  await page.fill('#fg_email', 'zoe@example.org'); await page.click('#forgotBtn');
  await page.waitForFunction(() => document.getElementById('forgotMsg').textContent.includes('reset link'));
  const mails = outbox(); const resetMail = mails[mails.length - 1];
  ok(resetMail.includes('Reset your LiDAR'), 'reset email was sent');
  const link = linkIn(resetMail, 'reset');
  await page.goto(base + '/app.html?reset=' + link);
  ok(await page.isVisible('#resetPanel') && !(await page.isVisible('#loginPanel')), 'reset link opens the new-password form');
  await page.fill('#rs_pw', 'short'); await page.click('#resetBtn');
  await page.waitForFunction(() => document.getElementById('resetMsg').textContent.length > 0);
  ok((await text('resetMsg')).length > 0, 'weak password rejected: ' + (await text('resetMsg')));
  await page.fill('#rs_pw', 'second-long-passphrase'); await page.click('#resetBtn');
  await page.waitForFunction(() => document.getElementById('loginErr').textContent.includes('Password changed'));
  await page.fill('#u', 'zoe'); await page.fill('#p', 'first-long-passphrase'); await page.click('#loginBtn');
  await page.waitForFunction(() => document.getElementById('loginErr').textContent.length > 0 && !document.getElementById('loginErr').textContent.includes('Password changed'));
  ok(await page.isVisible('#loginPanel'), 'old password refused after reset');
  await page.fill('#p', 'second-long-passphrase'); await page.click('#loginBtn');
  await page.waitForSelector('#appPanel:not(.hidden)'); ok(true, 'signed in with the reset password');
  // reuse of the link fails
  const p2 = await browser.newPage(); await p2.goto(base + '/app.html?reset=' + link); await p2.fill('#rs_pw', 'third-long-passphrase'); await p2.click('#resetBtn');
  await p2.waitForFunction(() => document.getElementById('resetMsg').textContent.length > 0);
  ok((await p2.textContent('#resetMsg')).includes('already used'), 'the reset link cannot be used twice'); await p2.close();
  // change password inside the app
  await page.click('#acctPanel summary');
  await page.fill('#cp_cur', 'second-long-passphrase'); await page.fill('#cp_new', 'fourth-long-passphrase'); await page.click('#cpBtn');
  await page.waitForFunction(() => document.getElementById('cpMsg').textContent.includes('changed'));
  ok(true, 'changed password in the account panel; still signed in: ' + await page.isVisible('#appPanel'));
  // delete
  await page.fill('#da_pw', 'wrong-wrong-wrong'); await page.click('#daBtn');
  await page.waitForFunction(() => document.getElementById('daMsg').textContent.length > 0);
  ok((await text('daMsg')).includes('incorrect'), 'delete needs the right password');
  await page.fill('#da_pw', 'fourth-long-passphrase'); await page.click('#daBtn');
  await page.waitForFunction(() => document.getElementById('loginErr').textContent.includes('deleted'));
  await page.fill('#u', 'zoe'); await page.fill('#p', 'fourth-long-passphrase'); await page.click('#loginBtn');
  await page.waitForFunction(() => document.getElementById('loginErr').textContent.length > 0 && !document.getElementById('loginErr').textContent.includes('deleted'));
  ok(true, 'account deleted; sign-in no longer works');
  ok(problems.length === 0, 'no unexpected page errors ' + JSON.stringify(problems));
  await browser.close(); srv.kill(); fs.rmSync(tmp, { recursive: true, force: true });
  console.log(failed ? 'E2E ACCOUNT FAILED' : 'E2E ACCOUNT OK'); process.exit(failed ? 1 : 0);
})().catch(e => { console.error('E2E ERROR', e); srv.kill(); process.exit(1); });
