// Orchestrates: read header -> chunk table -> N workers bin chunks -> merge -> fill -> render.
import { loadEngine } from './engine.js';

export async function processFile(file, opts, onProgress = () => {}) {
  const t0 = performance.now();
  const E = await loadEngine();
  const header = new Uint8Array(await file.slice(0, 1 << 18).arrayBuffer());
  const info = E.open(header);
  let chunks = [], tableBuf = null, work = [];
  const stride = Math.max(1, opts.preview || 1);
  if (info.compressed) {
    const ptr = new DataView(await file.slice(info.dataOffset, info.dataOffset + 8).arrayBuffer()).getBigUint64(0, true);
    const tbl = new Uint8Array(await file.slice(Number(ptr), file.size).arrayBuffer());
    tableBuf = new Uint8Array(8 + tbl.length); new DataView(tableBuf.buffer).setBigUint64(0, 8n, true); tableBuf.set(tbl, 8);
    chunks = E.setChunkTable(tableBuf);
    for (let i = 0; i < chunks.length; i += stride) work.push(i);
  } else {
    const batch = 1_000_000;
    for (let s = 0; s < info.points; s += batch) work.push([s, Math.min(batch, info.points - s)]);
  }
  // choose Class (ground) vs Lowest by probing the first chunk
  let mode = opts.mode ?? 0;
  if (mode === 0 && info.compressed) {
    const o = info.dataOffset + 8;
    const g = E.probeGround(new Uint8Array(await file.slice(o, o + chunks[0].bytes).arrayBuffer()), 0);
    if (g < 0.002) mode = 1;
  }
  const planned = info.compressed ? work.reduce((a, i) => a + chunks[i].points, 0) : info.points;
  const maxCells = opts.maxCells || 16_000_000;
  const res = opts.res || E.x.lidar_auto_res(BigInt(planned), maxCells);
  const grid = E.initAccum(res, mode, maxCells);
  const nWorkers = Math.max(1, Math.min(opts.workers || navigator.hardwareConcurrency || 4, 8, work.length));
  const t1 = performance.now();
  let donePts = 0; const progress = new Array(nWorkers).fill(0);
  const results = await Promise.all(Array.from({ length: nWorkers }, (_, k) => new Promise((resolve, reject) => {
    const w = new Worker(new URL('./worker.js', import.meta.url), { type: 'module' });
    w.onmessage = (ev) => {
      const m = ev.data;
      if (m.type === 'progress') { progress[k] = m.pts; onProgress({ points: progress.reduce((a, b) => a + b, 0), total: planned }); }
      else if (m.type === 'result') { w.terminate(); resolve(m); }
      else if (m.type === 'error') { w.terminate(); reject(new Error(m.message)); }
    };
    w.onerror = (e) => reject(new Error(e.message || 'worker failed'));
    const ids = work.filter((_, j) => j % nWorkers === k);
    w.postMessage({ file, header, tableBuf, res, mode, maxCells, ids });
  })));
  const t2 = performance.now();
  for (const r of results) { E.mergeAccum(r.acc, mode); donePts += r.pts; }
  const fin = E.finish();
  const t3 = performance.now();
  return { E, info, grid, res, mode, planned, points: donePts, workers: nWorkers, ...fin,
           timing: { headerMs: t1 - t0, binMs: t2 - t1, mergeFillMs: t3 - t2, totalMs: t3 - t0 } };
}
