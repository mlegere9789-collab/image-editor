import { processFile } from './pipeline.js';
const $ = (id) => document.getElementById(id);
let file = null, session = null;
const pick = (f) => { file = f; $('run').disabled = false; $('status').textContent = `${f.name}  (${(f.size/1e6).toFixed(1)} MB)`; };
$('drop').onclick = () => $('file').click();
$('file').onchange = (e) => e.target.files[0] && pick(e.target.files[0]);
['dragover','dragenter'].forEach(t => $('drop').addEventListener(t, e => { e.preventDefault(); $('drop').classList.add('over'); }));
['dragleave','drop'].forEach(t => $('drop').addEventListener(t, e => { e.preventDefault(); $('drop').classList.remove('over'); }));
$('drop').addEventListener('drop', e => e.dataTransfer.files[0] && pick(e.dataTransfer.files[0]));
function draw() {
  if (!session) return;
  const [az, sc] = $('detail').value.split(':').map(Number);
  const t = performance.now();
  const img = session.E.render(+$('layer').value, az, sc, $('contours').checked, parseFloat($('interval').value) || 0);
  const cv = $('cv'); cv.width = img.width; cv.height = img.height; cv.getContext('2d').putImageData(img, 0, 0);
  $('dl').disabled = false;
  window.__render = { w: img.width, h: img.height, ms: performance.now() - t };
}
['layer','detail','contours','interval'].forEach(id => $(id).addEventListener('change', draw));
$('run').onclick = async () => {
  $('run').disabled = true; $('dl').disabled = true; window.__done = false; window.__error = null;
  const q = new URLSearchParams(location.search);
  try {
    session = await processFile(file, { preview: +$('preview').value, res: q.get('res') ? +q.get('res') : 0, workers: q.get('workers') ? +q.get('workers') : 0, mode: q.get('mode') ? +q.get('mode') : 0 },
      p => { $('status').textContent = `Reading... ${(100*p.points/p.total).toFixed(0)}%`; });
    const t = session.timing;
    $('status').textContent = `${session.points.toLocaleString()} points, ${session.workers} workers\n${session.grid.w} x ${session.grid.h} cells @ ${session.res} m, z ${session.zmin.toFixed(1)}..${session.zmax.toFixed(1)} m\nread+bin ${(t.binMs/1000).toFixed(2)}s, merge+fill ${(t.mergeFillMs/1000).toFixed(2)}s, total ${(t.totalMs/1000).toFixed(2)}s`;
    draw();
    window.__result = { points: session.points, w: session.grid.w, h: session.grid.h, res: session.res, mode: session.mode, voids: session.voids, zmin: session.zmin, zmax: session.zmax, timing: t, workers: session.workers };
    window.__dem = () => Array.from(session.E.dem(session.grid.w, session.grid.h));
  } catch (e) { $('status').textContent = 'Error: ' + e.message; window.__error = e.message; }
  $('run').disabled = false; window.__done = true;
};
$('dl').onclick = () => $('cv').toBlob(b => { const a = document.createElement('a'); a.href = URL.createObjectURL(b); a.download = (file.name.replace(/\.[^.]+$/, '') || 'lidar') + '.png'; a.click(); });
