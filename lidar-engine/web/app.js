// Server-mode UI: sign in, resumable upload, job polling, results, admin.
// All server text is inserted with textContent (never innerHTML).
const $ = (id) => document.getElementById(id);
const el = (tag, props = {}, kids = []) => { const e = document.createElement(tag); Object.assign(e, props); kids.forEach(k => e.append(k)); return e; };
let token = sessionStorage.getItem('tok') || '', me = null, currentJob = null, cancelled = false;

async function api(method, path, body, raw) {
  const h = {}; if (token) h.Authorization = 'Bearer ' + token;
  let init = { method, headers: h };
  if (body !== undefined && !(body instanceof Blob)) { h['Content-Type'] = 'application/json'; init.body = JSON.stringify(body); }
  if (body instanceof Blob) init.body = body;
  const r = await fetch(path, init);
  if (r.status === 401 && token && path !== '/api/login') { signOut(); throw new Error('Session ended; please sign in again.'); }
  const data = await r.json().catch(() => ({}));
  if (!r.ok) { const e = new Error(data.error || ('HTTP ' + r.status)); e.status = r.status; throw e; }
  return data;
}
const fmtBytes = (n) => n >= 1e9 ? (n / 1e9).toFixed(1) + ' GB' : (n / 1e6).toFixed(0) + ' MB';

function showApp(on) { $('loginPanel').classList.toggle('hidden', on); $('appPanel').classList.toggle('hidden', !on); $('logout').classList.toggle('hidden', !on); }
function signOut() { token = ''; sessionStorage.removeItem('tok'); me = null; showApp(false); $('who').textContent = ''; }
async function loadMe() {
  me = await api('GET', '/api/me');
  $('who').textContent = `${me.username} (${me.role})`;
  const l = me.limits;
  $('limits').textContent = `Plan limits: files up to ${fmtBytes(l.max_input_bytes)}, ` +
    (l.jobs_per_month == null ? 'unlimited jobs' : `${me.jobs_this_month}/${l.jobs_per_month} jobs used this month`) +
    `, images up to ${(l.max_output_pixels / 1e6).toFixed(0)} megapixels, results kept ${l.retention_hours} h.`;
  $('adminPanel').classList.toggle('hidden', !l.can_administer);
  showApp(true); refreshJobs(); if (l.can_administer) refreshAdmin();
}
$('loginBtn').onclick = async () => {
  $('loginErr').textContent = '';
  try {
    const r = await api('POST', '/api/login', { username: $('u').value, password: $('p').value });
    token = r.token; sessionStorage.setItem('tok', token); $('p').value = ''; await loadMe();
  } catch (e) { $('loginErr').textContent = e.message; }
};
$('p').addEventListener('keydown', e => e.key === 'Enter' && $('loginBtn').click());
$('logout').onclick = async () => { try { await api('POST', '/api/logout'); } catch {} signOut(); };

$('file').onchange = () => { $('go').disabled = !$('file').files[0]; };

async function putChunk(id, offset, blob) {
  for (let attempt = 0; attempt < 6; attempt++) {
    try {
      const r = await fetch(`/api/uploads/${id}?offset=${offset}`, { method: 'PUT', headers: { Authorization: 'Bearer ' + token }, body: blob });
      if (r.ok) return (await r.json()).received;
      if (r.status === 409) { const s = await api('GET', `/api/uploads/${id}`); return s.received; } // resync after a lost response
      const d = await r.json().catch(() => ({})); throw Object.assign(new Error(d.error || 'upload failed'), { fatal: r.status < 500 && r.status !== 400 });
    } catch (e) {
      if (e.fatal || attempt === 5) throw e;
      await new Promise(res => setTimeout(res, 500 * 2 ** attempt));
      const s = await api('GET', `/api/uploads/${id}`).catch(() => null);
      if (s && s.received > offset) return s.received; // the chunk actually landed
    }
  }
}

$('go').onclick = async () => {
  const f = $('file').files[0]; if (!f) return;
  const layers = [...document.querySelectorAll('.layer:checked')].map(c => c.value);
  if (!layers.length) { $('err').textContent = 'Choose at least one layer.'; return; }
  $('err').textContent = ''; $('results').replaceChildren(); cancelled = false;
  $('go').disabled = true; $('cancel').classList.remove('hidden'); $('bar').classList.remove('hidden'); $('bar').value = 0;
  try {
    $('status').textContent = 'Starting upload...';
    const up = await api('POST', '/api/uploads', { filename: f.name, size: f.size });
    const step = Math.min(up.chunk_size, up.max_chunk); let off = 0; const t0 = performance.now();
    while (off < f.size) {
      if (cancelled) throw new Error('Cancelled.');
      const end = Math.min(off + step, f.size);
      off = await putChunk(up.id, off, f.slice(off, end));
      $('bar').value = 100 * off / f.size;
      const mbs = off / 1e6 / ((performance.now() - t0) / 1000);
      $('status').textContent = `Uploading ${fmtBytes(off)} of ${fmtBytes(f.size)} (${mbs.toFixed(1)} MB/s)`;
    }
    $('status').textContent = 'Checking file...';
    const done = await api('POST', `/api/uploads/${up.id}/complete`);
    const i = done.info; $('status').textContent = (i.points ? `${i.points.toLocaleString()} points, LAS ${i.las_version}, format ${i.point_format}${i.compressed ? ' (LAZ)' : ''}` : `${(i.format || '').toUpperCase()} file accepted`) + '. Queued...';
    const body = { upload: up.id, layers, detail: $('detail').value, contours: $('contours').checked, preview: +$('preview').value };
    if ($('interval').value) body.interval = +$('interval').value;
    if ($('zfactor').value) body.zfactor = +$('zfactor').value;
    const job = await api('POST', '/api/jobs', body); currentJob = job.id;
    $('bar').removeAttribute('value'); // indeterminate while processing
    await pollJob(job.id);
  } catch (e) { $('err').textContent = e.message; }
  $('go').disabled = !$('file').files[0]; $('cancel').classList.add('hidden'); $('bar').classList.add('hidden'); currentJob = null;
  loadMe().catch(() => {});
};
$('cancel').onclick = async () => { cancelled = true; if (currentJob) { try { await api('DELETE', `/api/jobs/${currentJob}`); } catch {} } };

async function pollJob(id) {
  for (;;) {
    const j = await api('GET', `/api/jobs/${id}`);
    $('status').textContent = `Job ${j.state}: ${j.stage}`;
    if (j.state === 'done') return showResults(id);
    if (j.state === 'failed') throw new Error('Processing failed: ' + (j.error || 'unknown error'));
    if (j.state === 'cancelled') throw new Error('Cancelled.');
    await new Promise(r => setTimeout(r, 1000));
  }
}
async function showResults(id) {
  const { links, valid_for_s } = await api('GET', `/api/jobs/${id}/links`);
  const box = $('results'); box.replaceChildren();
  for (const l of links) {
    if (!l.file.endsWith('.png')) continue;
    const world = links.find(x => x.file === l.file.replace('.png', '.pgw'));
    const cap = el('figcaption', {}, [el('span', { textContent: l.file }), el('span', {}, [el('a', { href: l.url, textContent: 'Download PNG' }), world ? el('span', { textContent: ' · ' }) : '', world ? el('a', { href: world.url, textContent: 'world file' }) : ''])]);
    box.append(el('figure', {}, [el('img', { src: l.url, alt: l.file, loading: 'lazy' }), cap]));
  }
  $('status').textContent = `Done. Download links are valid for ${Math.round(valid_for_s / 60)} minutes (reopen the job from Recent jobs for fresh links).`;
}

async function refreshJobs() {
  const { jobs } = await api('GET', '/api/jobs'); const box = $('jobs'); box.replaceChildren();
  if (!jobs.length) { box.textContent = 'None yet.'; return; }
  for (const j of jobs.slice(0, 10)) {
    const row = el('div', { style: 'margin:6px 0' }, [el('code', { textContent: j.id.slice(0, 8) }), ' ', `${j.state} · ${j.layers.join(', ')} · ${j.detail}`, ' ']);
    if (j.state === 'done') { const b = el('button', { className: 'ghost', textContent: 'Open', style: 'margin:0 0 0 8px;padding:3px 9px' }); b.onclick = () => showResults(j.id); row.append(b); }
    if (j.state === 'failed') row.append(el('span', { className: 'err', textContent: ' ' + (j.error || '') }));
    box.append(row);
  }
}

async function refreshAdmin() {
  const [{ users }, st] = await Promise.all([api('GET', '/api/admin/users'), api('GET', '/api/admin/stats')]);
  $('stats').textContent = `Queue: ${st.queued} queued, ${st.running} running · ${st.done} done, ${st.failed} failed · ${st.uploads} uploads (${fmtBytes(st.upload_bytes)}) · ${st.sessions} sessions`;
  const t = $('users'); t.replaceChildren(el('tr', {}, ['User', 'Role', 'Jobs this month', 'Status', ''].map(h => el('th', { textContent: h }))));
  for (const u of users) {
    const b = el('button', { className: u.disabled ? 'ghost' : 'danger', textContent: u.disabled ? 'Enable' : 'Disable', style: 'margin:0;padding:3px 9px' });
    b.disabled = u.username === me.username;
    b.onclick = async () => { await api('POST', `/api/admin/users/${u.username}/${u.disabled ? 'enable' : 'disable'}`); refreshAdmin(); };
    t.append(el('tr', {}, [u.username, u.role, String(u.jobs_this_month), u.disabled ? 'DISABLED' : 'active'].map(x => el('td', { textContent: x })).concat([el('td', {}, [b])])));
  }
}
$('mk').onclick = async () => {
  try {
    const r = await api('POST', '/api/admin/users', { username: $('nu').value, role: $('nr').value });
    $('newpw').textContent = `Created ${r.username} (${r.role}). Password (shown once): ${r.password}`; $('nu').value = ''; refreshAdmin();
  } catch (e) { $('newpw').textContent = e.message; }
};

// ---- self-service sign-up, email verification, password reset/change, account deletion, upgrade
let resetToken = '';
const only = (id) => { for (const p of ['loginPanel', 'signupPanel', 'forgotPanel', 'resetPanel']) $(p).classList.toggle('hidden', p !== id); };
$('showForgot').onclick = (e) => { e.preventDefault(); only('forgotPanel'); };
$('forgotBack').onclick = () => only('loginPanel');
$('forgotBtn').onclick = async () => {
  $('forgotMsg').className = 'err'; $('forgotMsg').textContent = '';
  try { const r = await api('POST', '/api/password/forgot', { email: $('fg_email').value }); $('forgotMsg').className = 'muted'; $('forgotMsg').textContent = r.message + ' (the link works once and expires in 1 hour).'; }
  catch (e) { $('forgotMsg').textContent = e.message; }
};
$('resetBtn').onclick = async () => {
  $('resetMsg').className = 'err'; $('resetMsg').textContent = '';
  try { await api('POST', '/api/password/reset', { token: resetToken, password: $('rs_pw').value }); $('rs_pw').value = ''; resetToken = ''; only('loginPanel'); $('loginErr').className = 'muted'; $('loginErr').textContent = 'Password changed. Sign in with the new password.'; }
  catch (e) { $('resetMsg').textContent = e.message; }
};
$('cpBtn').onclick = async () => {
  $('cpMsg').className = 'err'; $('cpMsg').textContent = '';
  try { await api('POST', '/api/password/change', { current: $('cp_cur').value, password: $('cp_new').value }); $('cp_cur').value = $('cp_new').value = ''; $('cpMsg').className = 'muted'; $('cpMsg').textContent = 'Password changed. Your other sessions were signed out.'; }
  catch (e) { $('cpMsg').textContent = e.message; }
};
$('daBtn').onclick = async () => {
  $('daMsg').textContent = '';
  if (!confirm('Permanently delete your account and all your data?')) return;
  try { await api('DELETE', '/api/account', { password: $('da_pw').value }); $('da_pw').value = ''; signOut(); only('loginPanel'); $('loginErr').className = 'muted'; $('loginErr').textContent = 'Your account and data were deleted.'; }
  catch (e) { $('daMsg').textContent = e.message; }
};
async function initPublic() {
  try {
    const c = await api('GET', '/api/config');
    $('signupToggle').classList.toggle('hidden', !c.signup_open);
  } catch {}
  const rs = new URLSearchParams(location.search).get('reset');
  if (rs) { resetToken = rs; $('loginPanel').classList.add('hidden'); $('resetPanel').classList.remove('hidden'); history.replaceState(null, '', location.pathname); }
  const v = new URLSearchParams(location.search).get('verify');
  if (v) {
    const box = $('verifyMsg'); box.classList.remove('hidden');
    try { const r = await api('GET', '/api/verify?token=' + encodeURIComponent(v)); box.textContent = `Email confirmed for ${r.username}. You can sign in now.`; }
    catch (e) { box.textContent = e.message; }
    history.replaceState(null, '', location.pathname);
  }
}
$('showSignup').onclick = (e) => { e.preventDefault(); only('signupPanel'); };
$('backLogin').onclick = () => only('loginPanel');
$('signupBtn').onclick = async () => {
  $('signupMsg').className = 'err'; $('signupMsg').textContent = '';
  try {
    const r = await api('POST', '/api/signup', { email: $('su_email').value, username: $('su_user').value, password: $('su_pw').value, accept_terms: $('su_terms').checked, website: $('su_web').value });
    $('signupMsg').className = 'muted'; $('signupMsg').textContent = r.message + ' (the link expires in 24 hours).'; $('su_pw').value = '';
  } catch (e) { $('signupMsg').textContent = e.message; }
};
$('upgrade').onclick = async () => { try { location.href = (await api('GET', '/api/billing/link')).url; } catch (e) { $('err').textContent = e.message; } };
initPublic().then(async () => {
  try { const c = await api('GET', '/api/config'); window.__billing = c.billing; } catch {}
  if (token) loadMe().then(() => $('upgrade').classList.toggle('hidden', !(window.__billing && me.role === 'user'))).catch(() => signOut());
});
