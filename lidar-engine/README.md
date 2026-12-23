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

## Inputs supported
| Format | Notes |
|---|---|
| LAS / LAZ 1.0-1.4 (formats 0-10) | CRS and units read from GeoKeys, WKT or the end-of-file records |
| E57 | via the `e57` crate: all scans, poses applied, spherical converted; local frame (never treated as lat/lon) |
| XYZ / TXT / CSV / PTS | any of `, ; tab space`; optional header row picks columns (x/y/z, lon/lat, elevation, classification) |
| PLY | ascii, binary little/big endian; vertex x/y/z (+ classification) |
| GeoTIFF / ESRI ASCII grid | single band, units from the file, geographic rasters handled |
| `.ldem` | this engine's DEM cache |

* **Anywhere on Earth:** text/PLY files whose header names **lon/lat** columns are projected to the UTM zone of
  their centre (never guessed from the numbers: a local frame near the origin looks identical to degrees).
  Horizontal and vertical units (metres, international/US survey feet) are read from the file and converted,
  so slopes, contours and the ground filter are always in metres. Polar data (> 84 degrees) is refused with a message.
* Not supported: proprietary scanner formats (RCP, ...), LAS with a non-metre/foot CRS unit, multi-band rasters.
  The upload page tells users to export those to LAZ.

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

## Validation on real data (USGS 3DEP, Rutland MA, tile 19TBG252698)

Real LAS 1.4 / point format 6 data, 59.7M points in the full tile, 1.5 x 1.5 km. Rows marked
"full tile" use the complete 289 MB file; the others were first measured on the first ~69% of it
(41.1M points, recovered with `lidar salvage`) and gave the same results.

| Full tile result | |
|---|---|
| All 1,195 chunks decode, third-party chunk table | 59,722,301 points (= header), 0 outside bounds, 12.2 M pts/s decode on 4 cores |
| Full pipeline, 4 cores | 59.7M points to 6 layers at 2x (9 Mpx each) + contours in 10.8 s, 582 MB peak memory |
| Accuracy vs USGS DEM, 1.89M cells with real ground points | mean -0.8 mm, RMSE 2.4 cm, 96.1% within 5 cm, 99.2% within 10 cm, 99.94% within 25 cm |

| Check | Result |
|---|---|
| CRS from the file | EPSG 6348 (NAD83(2011) / UTM 19N), read from the WKT record |
| Elevation range | 240.0-276.2 m (report: 239.6-275.0 m for the site window) |
| Ground fraction | 26.8% class 2 (forest) |
| Accuracy vs USGS's own 0.5 m bare-earth DEM (1.46M cells with real ground points) | mean bias -1 mm, RMSE 2.4 cm; 96.0% within 5 cm, 99.2% within 10 cm, 99.9% within 25 cm |
| Co-registration with the USGS DEM | exact (best shift 0, 0) |
| Unclassified-data ground filter, same tile with classes ignored (vs USGS DEM, all 2.25M cells) | lowest-point only: RMSE 3.76 m, 8.9% of cells >2 m too high. With the filter: RMSE 0.19 m (-2.6 cm bias), 99.2% within 0.5 m, 0.14% >2 m too high. Using the file's classes: RMSE 0.11 m |
| Real LAZ size | 4.73 bytes/point -> a 10 GB LAZ is about 2.1 billion points |
| Decode (real data), 1 / 2 / 4 threads | 3.6 / 6.5 / 14.1 M pts/s (3.9x on 4 cores) |
| Chunk reader vs a third-party-written chunk table (1,195 chunks, fixed 50,000) | parsed correctly; 44.2M points decoded, 0 outside header bounds; 38.4M points identical to the independent sequential decode (0 mismatches) |
| Full pipeline from real LAZ, 4 cores | 12.1 M pts/s; 41M points to 6 layers + contours in 4.7 s |

USGS derives its DEM from the same class-2 points, so this validates decoding, coordinates and the
GeoTIFF reader end to end; it is not an independent measurement of true ground height.

**10 GB real LAZ estimate (about 2.1 B points):** ~175 s on 4 cores, ~90 s on 8, ~50 s on 16
(assuming the linear scaling measured up to 4 cores).

`lidar salvage` recovers all decodable points from a truncated/damaged LAZ into a LAS;
`lidar recompress` turns a LAS into a valid LAZ (how the real-data benchmark file above was built).

## Browser build (WebAssembly): process files locally, nothing uploaded

```
rustup target add wasm32-unknown-unknown
./build-wasm.sh                       # -> web/lidar_engine.wasm (265 KB)
cd web && python3 -m http.server      # open http://localhost:8000
```
One WASM instance per Web Worker (no SharedArrayBuffer / threads build needed, so it also works in
Safari). JS reads the header and chunk table with `File.slice()`, each worker reads and decodes only
its own LAZ chunks, bins them into a private grid, and the main thread merges the grids, fills voids
and renders to a canvas (PNG via `toBlob`). Layer / detail / contour changes re-render from the DEM
in the page without re-reading the file. Supports LAZ v2, LAS 1.4 layered LAZ and uncompressed LAS.

End-to-end test in headless Chromium (`node web/e2e.cjs <file> <native.ldem> "workers=4"`) compares
the browser DEM with the native engine's DEM cell by cell:

| File | Points | Browser time (4 workers) | Max difference vs native |
|---|---|---|---|
| LAZ 1.4 (format 6) | 20M | 1.8 s | 1.0 mm |
| LAZ v2 (format 1) | 20M | 2.4 s | 1.0 mm |
| uncompressed LAS | 5M | 0.3 s | 1.0 mm |
| LAZ 1.4, 0.35 GB | 100M | 15.7 s | 1.0 mm |
| LAZ 1.4, 1.33 GB | 400M | 37 s | 1.0 mm |

(1 mm is the native engine's millimetre fixed-point quantisation.) Browser throughput is roughly
6-11 M points/s on 4 cores, about the same order as native, with no upload. Limits: grid capped at
16M cells per worker budget, LAZ/LAS only so far, 8 workers max.

## Server mode (upload + queue)

```
./target/release/lidar accounts init                      # creates admin + testlogin (passwords shown once)
./target/release/lidar serve --addr 127.0.0.1:8080        # then open http://127.0.0.1:8080
```
`web/app.html` is the sign-in / upload / results page; `web/index.html` is the private in-browser mode.

* **Auth:** bearer-token sessions; accounts re-checked on every request, so `accounts disable` (or the
  admin API) logs someone out immediately. Login lockout (5 failures per IP+user, 20 per IP, 15 min).
  Identical error for wrong password and unknown user.
* **Uploads:** resumable, strictly sequential 8 MB chunks; size checked against the role's limit and the
  10 GB hard cap before any bytes are accepted; file type verified from header bytes (a text file named
  `.laz` is rejected); max 3 unfinished uploads per user; unfinished uploads expire after 24 h.
* **Jobs:** priority queue (admin > tester > user, then FIFO). Free tier: 3 jobs/month, 1 GB, 16 Mpx,
  24 h retention. Tester/admin: no job quota, still 10 GB / 120 Mpx hard caps; testers have no admin
  rights. Failed, timed-out and cancelled jobs are refunded. Inputs are deleted as soon as the job ends.
* **Isolation:** every job runs the engine as a separate process: own process group (killed whole on
  cancel/timeout), CPU / address-space / file-size rlimits, wall-clock timeout, cleared environment, and
  (best effort) a private empty network namespace. A malformed file can only crash its own job.
  Verified: as root on a plain host the job sees only `lo`. The shipped compose file drops all capabilities,
  which also disables that call, so inside the default container the network cut-off is NOT active; the other
  limits are. The engine contains no network code and runs with a cleared environment; if you need the cut-off
  inside Docker, add `cap_add: [SYS_ADMIN]` (a trade-off) or run on bare metal with the systemd unit.
* **Downloads:** HMAC-SHA256 signed links bound to job + file name, 15 minute expiry; nothing is browsable.
  API responses are `no-store`; strict CSP, `nosniff`, no framing.
* **Admin API:** list/create/disable/enable users, queue stats (testers get 403). Admins can't be created
  or edited through the API.

### Accounts, sign-up and billing
* `lidar serve --open-signup --base-url https://your.domain` lets anyone create a free account: unique email,
  password policy (12+ chars, not containing the username), reserved names, disposable-email blocklist, hidden
  honeypot field, terms checkbox, email verification link (HMAC-signed, 24 h, bound to the username) and
  deletion of unverified accounts after 48 h. Loose limit on attempts (30/h/IP) so typos don't lock anyone out;
  strict budget (3/h/IP, 200/h overall) on anything that sends mail. A sign-up with an already-registered address
  returns the same response and mails the owner instead (no account enumeration, no mail-bombing).
* Forgot / reset / change password and account deletion: `POST /api/password/forgot` always answers the same way
  (no account enumeration) and mails a link that is bound to the current password hash, so it works **once** and dies
  with any password change; it expires in 1 hour; mail is budgeted 3/h per recipient, 3/h per IP, 200/h overall. A reset
  signs out all of that user's sessions. `POST /api/password/change` needs the current password and signs out the user's
  other sessions. `DELETE /api/account` (password-confirmed; refused while a job/upload is running, for Pro until the
  subscription is cancelled, and for admin/tester accounts) erases the account, uploads and results. Admin passwords are
  rotated from the CLI (`lidar accounts rotate`), and the shared tester password only by the admin. Covered by server
  tests and a browser test (`web/e2e-account.cjs`).
* Mail: every message is written to `data/outbox/`; set `--mail-command "sendmail -t"` (or any program that
  reads a full message on stdin) to actually deliver it.
* **Pro plan:** 10 GB files, 50 jobs/month, 64 Mpx, 30 day retention, queue priority over free. Create a Stripe
  Payment Link, pass it as `--payment-link`, and point a Stripe webhook at `/api/stripe/webhook` with
  `LIDAR_STRIPE_WEBHOOK_SECRET` set. The signature (`t=...,v1=HMAC-SHA256`) is verified with a 5 minute
  tolerance; `checkout.session.completed` upgrades the user named by `client_reference_id`, cancellation /
  unpaid events downgrade them, and admin/tester accounts are never touched. Tested with locally signed events;
  not yet tried against live Stripe.
* Per-IP limits on login (and a per-user API ceiling of 60 req/s) in addition to the account lockout.
* `web/terms.html` is starter text only: get it reviewed before launch.

### Deploying (Docker + automatic HTTPS)
```
cd deploy && cp .env.example .env && $EDITOR .env      # domain, SMTP, optional Stripe
docker compose up -d --build
docker compose exec app cat /data/FIRST_RUN_CREDENTIALS.txt    # admin + testlogin passwords, shown once
docker compose exec app rm  /data/FIRST_RUN_CREDENTIALS.txt
```
`deploy/` also has a hardened systemd unit for bare metal. The compose file publishes only Caddy (80/443); Caddy
terminates TLS, enforces slow-body timeouts (3 min per 8 MB chunk), caps request bodies at 17 MB and overwrites
`X-Forwarded-For`. The entrypoint (tested) bootstraps the accounts on first run and wires SMTP via `msmtp`.
**Full stack verified over HTTPS** (app + real Caddy on a Docker network, `localhost` with Caddy's internal CA): HTTP->HTTPS
308, TLS 1.3, HSTS + CSP, the app port unreachable except through Caddy, self sign-up with a working emailed verification link
(correct `https://` base URL), an 80 MB chunked upload, job and signed PNG download all through the proxy.

**Verified in a real Docker daemon:** the image builds (144 MB; full release build + wasm inside the container),
runs as non-root uid 10001 with `--read-only --cap-drop ALL --security-opt no-new-privileges`, creates the first-run
accounts (0600), reports `healthy`, and processes a 20M-point upload to signed-download PNGs in 3.6 s. The Caddyfile
passes `caddy validate`, the compose file passes `docker compose config`, and with real Caddy in front of the real
container: a spoofed `X-Forwarded-For` is overwritten (the app sees the true client), a 20 MB body is refused with
413, and the security headers are present. Caveats: this sandbox needed host networking and a TLS-inspecting proxy,
so the verification build used the same Dockerfile with only `apt` switched to HTTPS (and the proxy CA supplied via
`deploy/extra-ca/`); public TLS issuance (Let's Encrypt for a real domain) was not exercised here.

Deploy notes: bind to localhost and put Caddy/nginx in front for TLS, request timeouts and
`--trust-proxy` (only then is `X-Forwarded-For` used for lockouts). Run as an unprivileged user with the
data directory on a disk sized for ~2x your largest allowed upload x concurrent users. State other than
usage counts is in memory and in `data/`: a restart clears queued jobs and in-flight uploads.
Not built / not verified live: Stripe and SMTP against real accounts (only simulated: signature-verified webhook tests
and the outbox), per-user storage quotas beyond the per-job and retention limits, 2FA, and OAuth/social login.

## Robustness against malicious / corrupt uploads
The server accepts untrusted files, so the engine was fuzzed: ~4,600 randomly corrupted files (truncations, bit flips,
header/VLR hammering, corrupted chunk tables and tails, zero-byte insertions) across LAZ v2, LAS 1.4 LAZ, uncompressed
LAS, CSV, XYZ, PLY ascii/binary and E57, each run with the same style of memory/CPU limits as a job. Fuzzing found and
fixed four real bugs: corrupt E57 data hung the converter forever (errors were counted instead of fatal), a single
1e100 coordinate overflowed the grid-size arithmetic to zero cells (panic), a corrupted LAS record length requested
a ~260 GB buffer (abort), and header bounds of NaN/1e300 were not validated. Final rounds: 1,600 + 1,800 files with
0 hangs, 0 panics, 0 aborts. Every one of those has a regression test. Jobs are additionally bounded by a time limit
that scales with input size (5 min + 3 min per GB, capped by the server setting) so a stalled job cannot hold the
worker for hours. Not fuzzed: GeoTIFF/ASC inputs and the WebAssembly build's own parsing path.

### HTTP-level abuse probe
Path traversal (`/../`, `%2e%2e`, `/dl/../`), requests for `accounts.json`/`secret.key`/dotfiles/test scripts, null bytes,
CRLF injection, request-smuggling shapes (duplicate `Content-Length`, `Content-Length` + `chunked`), 200 KB headers, 5,000
headers, 100 KB URLs, deep-nested JSON, `TRACE`, garbage bytes, `Expect: 100-continue` with a 10 TB body, and 400
simultaneous half-open (slowloris) connections: all answered 4xx or closed, none crashed the server. **This probe found a
real remote-crash bug:** `tiny_http` 0.12 allocated as many bytes as the client's `Content-Length` header *claimed*
whenever a handler rejected a request without reading its body, so one unauthenticated `POST` with
`Content-Length: 10000000000000` aborted the whole process (it also had no read timeout, so idle connections lived
forever). Both are fixed in a vendored, 2-spot-patched copy of the crate (`vendor/tiny_http`, MIT/Apache, patches
marked `LOCAL PATCH`); regression tests fail on the stock crate (process abort) and pass on the patched one.

## Load test (real server binary, 4 cores)
**Larger run:** 60 users calling the API continuously (76,600 requests in 61 s = 1,248/s) while 4 users repeatedly uploaded
80 MB files and ran jobs (16 jobs): 0 errors, p50 2.1 ms / p95 19.8 ms / p99 35.9 ms, all 16 jobs done (slowest
end-to-end 15.7 s, queued behind others), server memory flat (616 -> 617 MB). **Smaller first run:**
12 users calling the API continuously (~380 req/s) while 4 users each uploaded an 80 MB LAZ and ran a job:
0 errors, API latency p50 0.8 ms / p95 3.7 ms / p99 8.8 ms, each upload took 0.3 s, jobs ran in order (~3 s each),
all inputs deleted afterwards. Pushing one user past 60 requests/s correctly yields 429s. (A 1,900 req/s burst
from 12 users had p99 27 ms.) Not tested: hundreds of users, WAN-speed uploads, multi-day soak.

## Known limitations / next steps
* Ground = class 2. Unclassified data (or `--ground filtered`) uses lowest-point-per-cell followed by a
  progressive morphological filter on the grid (see the real-data table). It is a simple grid filter, not
  SMRF/CSF on the raw points: expect centimetre-level quality under open sky and decimetre-level under dense
  canopy or on very steep terrain.
* Single grid in memory (default cap 100M cells); needs tiling for continent-scale extents.
* PNG encode is single-threaded per image; large single images are the critical path
  (strip-parallel deflate would fix it).
* No CRS reprojection; geographic DEMs are handled with a metric cell-size approximation.
* Contours are drawn, not exported as vectors (needs segment joining -> GeoJSON/DXF).
* Browser/WASM build, COPC/E57/PLY/XYZ readers, job queue, auth and billing are later phases.
