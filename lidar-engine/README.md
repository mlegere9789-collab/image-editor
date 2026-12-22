# lidar-engine (spike)

Rust engine that turns LiDAR (point cloud or DEM) into hillshade, slope, local-relief,
tinted-elevation and contour PNGs. This is **phase 1** of the LiDAR web service plan:
prove quality and speed before building any web layer.

```
cargo build --release
./target/release/lidar render input.laz --out-dir out --layers all --contours --detail high
./target/release/lidar render input.laz --out-dir out --preview 10 --detail low   # instant preview
./target/release/lidar dem input.laz --out cache.ldem                              # ingest once
./target/release/lidar render cache.ldem --out-dir out --detail ultra              # re-render in seconds
./target/release/lidar gen --out test.laz --points 100000000 --size-m 2000 --format 6
```

## Design
* **Ingest once, render many.** Points -> cached `Dem` (`.ldem`). Every layer / detail level is a
  cheap render from the DEM, so the "detail toggle" never re-reads the point cloud.
* **Streaming, bounded memory.** LAZ is decoded chunk-by-chunk in parallel (own chunk index with
  `pread` + per-chunk decode); points are binned into lock-free atomic grids. Memory scales with
  the grid, not the file (400M points -> ~1 GB RSS).
* **Selective decode.** For LAS 1.4 layered LAZ (formats 6+) only X/Y/Z/class/returns are decoded.
* **Instant preview.** `--preview N` decodes every N-th chunk and fills gaps by push-pull
  interpolation.
* **Hi-res output** upsamples the DEM *before* shading (smooth), not the shaded pixels.
* **Layers** render and PNG-encode concurrently. Georeferencing via `.pgw` world files.
* No GDAL/PROJ dependency in the core, so the same code can be built for WebAssembly later.

## Inputs supported in this spike
LAS/LAZ 1.0-1.4 (formats 0-10), GeoTIFF (single band, any common sample type, geographic or
projected), ESRI ASCII grid, `.ldem` cache. Everything else (E57, PLY, XYZ, COPC hierarchy, ZIP,
folders of tiles, CRS reprojection) is planned via a PDAL/GDAL fallback worker.

## Measured performance (4-core sandbox, synthetic scan-ordered data)

| Workload | Time |
|---|---|
| Decode only, LAZ v2 (format 1) | 11.2 M pts/s (3.2 M/s/core, scales linearly with cores) |
| Decode only, LAS 1.4 (format 6), selective | 15.3 M pts/s (full decode: 10.6) |
| 100M pts (0.35 GB) -> all 6 layers + contours, 4 Mpx | 9.3 s total |
| 400M pts (1.33 GB) -> all 6 layers + contours, 16 Mpx | 35.5 s total (ingest 27.5 s), 1.08 GB RSS |
| 400M pts instant preview (`--preview 20`) | 1.6 s |
| Re-render from cached DEM, 16 Mpx x 6 layers (high detail) | 9.6 s (render ~1 s; PNG encode is the rest) |

**Extrapolation to a 10 GB LAZ** (1.3-3 B points depending on bytes/point): roughly 1.5-3.5 min on
4 cores, 45-105 s on 8 cores, 25-55 s on 16. LAZ decode is the floor (arithmetic coding), so
"lightning fast" at 10 GB means: preview in seconds + full result in about a minute or two on a
multi-core box, not instant. **Needs confirmation on real data** (synthetic data has no sensor
noise, so real files may decode slower or faster).

## Known limitations / next steps
* Ground = class 2, else lowest point per cell. No real ground filter (SMRF/CSF) yet.
* Single grid in memory (default cap 100M cells); needs tiling for continent-scale extents.
* PNG encode is single-threaded per image; large single images are the critical path
  (strip-parallel deflate would fix it).
* No CRS reprojection; geographic DEMs are handled with a metric cell-size approximation.
* Contours are drawn, not exported as vectors (needs segment joining -> GeoJSON/DXF).
* Browser/WASM build, COPC/E57/PLY/XYZ readers, job queue, auth and billing are later phases.
