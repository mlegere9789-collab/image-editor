// One Web Worker = one WASM instance. It reads ITS chunks straight from the local File
// (File.slice -> arrayBuffer), decodes + bins them, then returns its partial grid.
import { loadEngine } from './engine.js';

self.onmessage = async (ev) => {
  const { file, header, tableBuf, res, mode, maxCells, ids, rawBatch } = ev.data;
  try {
    const E = await loadEngine();
    const info = E.open(header);
    let chunks = [];
    if (info.compressed) chunks = E.setChunkTable(tableBuf);
    E.initAccum(res, mode, maxCells);
    let done = 0, pts = 0;
    if (info.compressed) {
      // absolute file offset of each chunk (cumulative compressed sizes after the 8-byte table pointer)
      const offs = new Array(chunks.length); let o = info.dataOffset + 8;
      for (let i = 0; i < chunks.length; i++) { offs[i] = o; o += chunks[i].bytes; }
      for (const i of ids) {
        const buf = new Uint8Array(await file.slice(offs[i], offs[i] + chunks[i].bytes).arrayBuffer());
        pts += E.binChunk(buf, i);
        if (++done % 8 === 0) self.postMessage({ type: 'progress', done, pts });
      }
    } else {
      for (const [start, count] of ids) { // [first record, record count] batches of an uncompressed LAS
        const a = info.dataOffset + start * info.recLen;
        const buf = new Uint8Array(await file.slice(a, a + count * info.recLen).arrayBuffer());
        pts += E.binRaw(buf);
        self.postMessage({ type: 'progress', done: ++done, pts });
      }
    }
    const acc = E.exportAccum(mode);
    const transfer = Object.values(acc).map(a => a.buffer);
    self.postMessage({ type: 'result', acc, pts }, transfer);
  } catch (e) {
    self.postMessage({ type: 'error', message: String(e && e.message || e) });
  }
};
