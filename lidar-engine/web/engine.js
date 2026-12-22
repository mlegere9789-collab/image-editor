// Thin JS wrapper over the lidar_engine WebAssembly module (C ABI, no bindgen).
export async function loadEngine(url = new URL('./lidar_engine.wasm', import.meta.url)) {
  const resp = await fetch(url);
  const { instance } = await WebAssembly.instantiate(await resp.arrayBuffer(), {});
  const x = instance.exports;
  const mem = () => x.memory.buffer;
  const E = {
    x,
    put(u8) { const p = x.lidar_alloc(u8.length); new Uint8Array(mem(), p, u8.length).set(u8); return p; },
    free(p, n) { x.lidar_free(p, n); },
    err() { return new TextDecoder().decode(new Uint8Array(mem(), x.lidar_err_ptr(), x.lidar_err_len())); },
    // run a call that takes (ptr,len,...) over a Uint8Array, freeing the temp copy
    withBytes(u8, f) { const p = E.put(u8); try { return f(p, u8.length); } finally { E.free(p, u8.length); } },
    open(headerBytes) {
      if (!E.withBytes(headerBytes, (p, n) => x.lidar_open(p, n))) throw new Error('not a readable LAS/LAZ file: ' + E.err());
      return {
        points: Number(x.lidar_info_u64(0)), dataOffset: Number(x.lidar_info_u64(1)), recLen: Number(x.lidar_info_u64(2)),
        format: Number(x.lidar_info_u64(3)), compressed: !!x.lidar_info_u64(4), epsg: Number(x.lidar_info_u64(5)) || null,
        chunkSize: Number(x.lidar_info_u64(6)),
        min: [0, 1, 2].map(i => x.lidar_info_f64(i)), max: [3, 4, 5].map(i => x.lidar_info_f64(i)),
      };
    },
    setChunkTable(buf) { // buf = [u64 8][table bytes]
      const n = E.withBytes(buf, (p, l) => x.lidar_set_chunk_table(p, l));
      if (n < 0) throw new Error('bad chunk table: ' + E.err());
      const chunks = [];
      for (let i = 0; i < n; i++) chunks.push({ bytes: Number(x.lidar_chunk_bytes(i)), points: Number(x.lidar_chunk_points(i)) });
      return chunks;
    },
    initAccum(res, mode, maxCells) { if (!x.lidar_init_accum(res, mode, maxCells)) throw new Error(E.err()); return { w: x.lidar_grid_w(), h: x.lidar_grid_h() }; },
    binChunk(u8, idx) { const r = E.withBytes(u8, (p, n) => x.lidar_bin_chunk(p, n, idx)); if (r < 0n) throw new Error('chunk ' + idx + ': ' + E.err()); return Number(r); },
    binRaw(u8) { const r = E.withBytes(u8, (p, n) => x.lidar_bin_raw(p, n)); if (r < 0n) throw new Error(E.err()); return Number(r); },
    probeGround(u8, idx) { return E.withBytes(u8, (p, n) => x.lidar_probe_ground(p, n, idx)); },
    exportAccum(mode) { // copies out of wasm memory (transferable)
      const n = x.lidar_acc_cells();
      if (mode === 0) return { sum: new Float64Array(mem(), x.lidar_acc_sum_ptr(), n).slice(), cnt: new Uint32Array(mem(), x.lidar_acc_cnt_ptr(), n).slice() };
      return { ext: new Float32Array(mem(), x.lidar_acc_ext_ptr(), n).slice() };
    },
    mergeAccum(a, mode) {
      let ps = 0, pc = 0, pe = 0;
      if (mode === 0) {
        ps = x.lidar_alloc(a.sum.byteLength); new Float64Array(mem(), ps, a.sum.length).set(a.sum);
        pc = x.lidar_alloc(a.cnt.byteLength); new Uint32Array(mem(), pc, a.cnt.length).set(a.cnt);
      } else { pe = x.lidar_alloc(a.ext.byteLength); new Float32Array(mem(), pe, a.ext.length).set(a.ext); }
      const ok = x.lidar_acc_merge(ps, pc, pe);
      if (mode === 0) { E.free(ps, a.sum.byteLength); E.free(pc, a.cnt.byteLength); } else E.free(pe, a.ext.byteLength);
      if (!ok) throw new Error(E.err());
    },
    finish() { const r = x.lidar_finish(); if (r < 0n) throw new Error(E.err()); return { voids: Number(r), zmin: x.lidar_dem_z(0), zmax: x.lidar_dem_z(1) }; },
    dem(w, h) { return new Float32Array(mem(), x.lidar_dem_ptr(), w * h).slice(); },
    render(layer, azimuths, scale, contours, interval) {
      if (!x.lidar_render(layer, azimuths, scale, contours ? 1 : 0, interval || 0)) throw new Error(E.err());
      const w = x.lidar_img_w(), h = x.lidar_img_h();
      return new ImageData(new Uint8ClampedArray(mem(), x.lidar_rgba_ptr(), w * h * 4).slice(), w, h);
    },
  };
  return E;
}
