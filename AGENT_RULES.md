# Victory Engineering Rules (CGBJ 8c/16t + RTX 3070 8GB + 16GB RAM)

These rules govern all engineering sessions in this repository during our structured optimization effort for the target hardware profile:
- **CPU:** AMD Ryzen 7 3700X (8 cores / 16 threads, Zen 2)
- **GPU:** NVIDIA GeForce RTX 3070 (8 GB GDDR6 VRAM, 8 GiB local budget under WDDM)
- **RAM:** 16 GB system memory

---

## 1. Build & Verification Gate

- **Mandatory workspace check:** Never modify anything inside `crates/` without running `cargo check --workspace` immediately after **every** edit. Do not stack unverified edits across multiple subsystems.
- **Unit & regression tests:** Whenever modifying logic in a crate (`victory-gpu`, `victory-hle`, etc.), run the relevant crate tests (`cargo test -p <crate> --locked`) before moving to runtime benchmarking.
- **Release binary sync:** Before running `benchmarks/run_bench.py`, rebuild `target/release/victory.exe` (`cargo build --release --locked -p victory`) so benchmark measurements reflect the current commit/working tree.

## 2. Single-Subsystem Isolation & Benchmarking

- **One subsystem per change:** Keep each optimization strictly isolated to a single subsystem (e.g., write-watch/guard tracking in `watch`/`titlewrite`, indexed-texture hashing/upload in `draw`/`texture`, or VRAM/staging admission in `shadow`/`pool`/`residency`).
- **Independent measurement:** Measure every optimization independently using `python benchmarks/run_bench.py` and compare against the previous row in `benchmarks/results.csv`. Do not bundle unrelated changes into a single measurement cycle.
- **Reversible flags where appropriate:** For non-trivial hot-path behavioral changes, prefer gating behind an environment switch (following the existing `VICTORY_*` `OnceLock<bool>` pattern) until verified across multiple benchmark runs.
- **Honest baselines:** Compare changes against the same launcher configuration (`Play-VIctory-4GB.cmd` baseline with `VICTORY_LOG=info` and `VICTORY_POKE` active) and scene window. Treat < 5% run-to-run variance as noise (`docs/profiling.md`).

## 3. Rendering Correctness Invariants

- **Zero geometry/mesh regressions:** Never drop character skin/head meshes, blendshape passes, or road/world surfaces to gain FPS. Specifically preserve:
  - Required initialization and bake producers (`CS_ComputeBlendshapeMappings`, `PS_BakeDecorations_*`, screen passes in `crates/victory-gpu/src/pipeline/make.rs` and `crates/victory-gpu/src/draw.rs`).
  - Full-length root SRV/UAV bindings (do not re-introduce truncation that drops mesh vertex streams).
  - Required wave64-to-wave32 compute lowering (`VICTORY_WAVE_WIDE=last`).
- **Coherency guarantees:** Never skip CPU-to-GPU refreshes or GPU-to-CPU writebacks without proving the memory range is invariant or write-combined-only per `VICTORY_WC_NO_BACK` rules (`crates/victory-gpu/src/shadow.rs`).
- **No silent descriptor nulling:** Do not drop or null out valid indexed texture descriptors (`HostHeap`) just to save staging work; defer cleanly via `TextureQueue` / `residency` admission so textures stream in without missing surfaces.

## 4. Target Hardware & Memory Discipline (8GB VRAM / 16GB RAM)

- **Prevent WDDM PCIe paging:** Local VRAM usage (`DXGI_MEMORY_SEGMENT_GROUP_LOCAL`) must stay within the WDDM budget (~7.1–7.3 GiB usable on 8 GB cards) after accounting for `VICTORY_CARD_ROOM_FOR_TARGETS_MB` and `VICTORY_CARD_BUFFERS_MB`. Pushing allocations into `NON_LOCAL` shared memory turns frame time into PCIe bus traffic.
- **Prevent 16GB host RAM / commit exhaustion:** Respect `residency::admit_texture_pass`, `residency::allow_staging_growth`, and `pool` reclaim limits. Do not retain unbounded staging buffers, host mirrors, or write-watch vectors across frames.
- **Respect 8c/16t core count:** Avoid spawning thread pools that starve the title's own threads or the D3D12 preparing/recording thread on a 16-thread CPU.

## 5. Asset Policy & Repository Hygiene

- **Rule #1 (`docs/asset-policy.md`):** Never commit game assets, executable dumps, shader binaries, or long hex/base64 payloads. Verify staged/tracked files comply with `cargo xtask policy`.
- **No debug leftovers:** Keep session logs inside `logs/` (gitignored) and benchmark telemetry in `benchmarks/results.csv`.
