// End-to-end test: serve web/, load a file in headless Chromium, compare the browser DEM with a native .ldem.
const { chromium } = require('playwright');
const http = require('http'), fs = require('fs'), path = require('path');
const [,, file, ldem, extra = ''] = process.argv;
const root = __dirname;
const types = { '.html': 'text/html', '.js': 'text/javascript', '.wasm': 'application/wasm' };
const srv = http.createServer((q, r) => {
  const p = path.join(root, q.url.split('?')[0] === '/' ? 'index.html' : q.url.split('?')[0]);
  if (!fs.existsSync(p)) { r.writeHead(404); return r.end(); }
  r.writeHead(200, { 'content-type': types[path.extname(p)] || 'application/octet-stream' }); fs.createReadStream(p).pipe(r);
});
(async () => {
  await new Promise(r => srv.listen(0, r));
  const port = srv.address().port;
  const browser = await chromium.launch();
  const page = await browser.newPage();
  page.on('pageerror', e => console.log('PAGE ERROR:', e.message));
  page.on('console', m => m.type() === 'error' && console.log('console.error:', m.text()));
  await page.goto(`http://localhost:${port}/index.html?${extra}`);
  await page.setInputFiles('#file', file);
  await page.click('#run');
  await page.waitForFunction(() => window.__done === true, null, { timeout: 280000 });
  const err = await page.evaluate(() => window.__error);
  if (err) { console.log('ERROR:', err); process.exitCode = 1; await browser.close(); srv.close(); return; }
  const r = await page.evaluate(() => window.__result);
  const rend = await page.evaluate(() => window.__render);
  console.log('browser:', JSON.stringify({ points: r.points, grid: `${r.w}x${r.h}`, res: r.res, mode: r.mode, voids: r.voids, z: [+r.zmin.toFixed(2), +r.zmax.toFixed(2)], workers: r.workers, binMs: Math.round(r.timing.binMs), totalMs: Math.round(r.timing.totalMs), renderMs: Math.round(rend.ms), canvas: `${rend.w}x${rend.h}` }));
  if (ldem) {
    const buf = fs.readFileSync(ldem);
    const w = buf.readUInt32LE(8), h = buf.readUInt32LE(12);
    const native = new Float32Array(buf.buffer.slice(buf.byteOffset + 68, buf.byteOffset + 68 + w * h * 4));
    const dem = await page.evaluate(() => window.__dem());
    let maxd = 0, sum = 0, n = 0, bad = 0;
    for (let i = 0; i < native.length; i++) { const d = Math.abs(native[i] - dem[i]); if (!(d <= 1)) bad++; maxd = Math.max(maxd, d); sum += d; n++; }
    console.log(`parity vs native DEM: ${w}x${h} cells, max |diff| = ${maxd.toFixed(4)} m, mean = ${(sum / n).toFixed(5)} m, cells off by >1 m: ${bad}`);
  }
  await page.locator('#cv').screenshot({ path: process.env.SHOT || '/tmp/claude-0/s/146464672902/scratchpad/lidar/web_canvas.png' });
  await browser.close(); srv.close();
})();
