# Victory Architecture Map (`victory-hle` & `victory-gpu`)

Technical map of the frame loop and the three primary performance subsystems relevant to an **AMD Ryzen 7 3700X (8c/16t) + NVIDIA RTX 3070 (8 GB VRAM) + 16 GB RAM** host running the CGBJ fork.

---

## 1. End-to-End Frame Loop (`victory-hle` → `victory-gpu` → Host D3D12)

### High-Level Flow

1. **Title Pacing (`crates/victory-gpu/src/frame.rs`)**
   - `set_interval` initializes the global `CLOCK` (`Mutex<Option<Clock>>`).
   - `wait` blocks until the next tick for `kind` (`ORIGIN = 0`, vblank, flip). On `ORIGIN` (or `TOKEN_ON_TIMEOUT`), it increments `FRAME: AtomicU64` (`frame::current()`) and returns the frame token to the title.
2. **HLE Boundary & Memory Hooks (`crates/victory-hle/src/modules/`)**
   - `d3d12x.rs` (`create_device`): wires `xmem::XMemAlloc`, `xmem::XMemFree`, `xmem::map_alias`, and `xmem::map_aliases` into `victory_gpu::resource`, installs `host_gpu_failed`, and delegates to `victory_gpu::device::create`.
   - `xmem.rs`, `dstorage.rs`, and `files.rs` notify `victory-gpu` whenever title memory is allocated, write-combined, mapped/unmapped as physical-page views, freed, or overwritten by I/O.
3. **Command List Recording (`crates/victory-gpu/src/list.rs`, `draw.rs`, `pipeline.rs`, `descriptor/host.rs`)**
   - `list::HostList` keeps the console inline put/limit pointers at zero so every D3D12.X command reaches `victory-gpu`.
   - `pipeline::bound` / `pipeline::host_pipeline` look up translated host PSOs from `pipeline::make::Pending` (compiled off-thread by pipeline workers within a per-frame wait budget; missed draws/dispatches are counted via `draw::dropped` -> `pipeline::note_drop`).
   - `draw::State` tracks root arguments, descriptor tables, and heap bindings; calls `State::heap_textures` to stream/recheck indexed textures and `draw::readable` / `draw::root_view` / `shadow::Shadow::refresh` to queue deferred CPU->GPU memory refreshes onto the `HostList`.
4. **Queue Execution & Async Submission (`crates/victory-gpu/src/queue.rs`, `queue/behind.rs`, `host.rs`)**
   - Queue `ExecuteCommandLists` / `Signal` / `Wait` / `Present` (`queue::present`) either run synchronously or are enqueued onto `queue::behind::Lane` (`Lane::serve`) when `VICTORY_ASYNC_SUBMIT` is active.
   - `host::Host::submit` acquires `Host::submitted`, settles conflicting in-flight GPU work if needed (`settle`, `settle_stale`), executes `watch::ask_once` for all deferred refresh ranges, flushes CPU->GPU buffer/texture uploads (`Batch::fill` / `Batch::flush`), snapshots GPU-writable ranges (`shadow::take_snapshots`), schedules card-side compare/rehash passes (`card_before`), and calls `ID3D12CommandQueue::ExecuteCommandLists` + `Signal`.
   - When `VICTORY_RELAY` is active, a dedicated relay thread lands completed flights, fetches GPU-written buffers back to host/title memory, and signals title fences/bottom-of-pipe writes.
5. **Presentation & Telemetry (`crates/victory-gpu/src/queue.rs`, `host.rs`)**
   - `queue::present` increments `FRAMES`, logs `"frame presented ..."` on power-of-two frames, and invokes `Host::present_planes` (with optional two-plane composition via `compose.rs`).
   - `host::Meter::frame` samples elapsed wall time, `SUBMISSION_US`, `PREPARING`, `COPY_BACK`, `draw::taken_dropped`, `Host::video_memory()`, `TextureQueue` counters, and `pipeline::take_drops()`, emitting the periodic `VICTORY_LOG=info` telemetry lines every 5 seconds.
   - Once per second inside `Host::submit`, `host::sweep()` runs `residency::refresh()`, `pool::room()`, and idle reclamation (`shadow::let_go_idle`, `texture::let_go_idle`, `resource::let_go_idle`).

---

## 2. Subsystem 1: CPU Memory Write Tracking & Synchronization (`xmem` / `watch` / `titlewrite`)

Victory runs title code natively on the host CPU while host D3D12 reads/writes mirrored buffers (`shadow::Shadow`) and textures (`texture::Staging`). Title memory uses two fundamentally different backing mechanisms in `xmem.rs`, which drives a dual write-tracking architecture in `watch.rs` + `titlewrite.rs`:

### A. Private `VirtualAlloc2` Allocations (`MEM_WRITE_WATCH`)
- **File & Functions:**
  - `crates/victory-hle/src/modules/xmem.rs`: `XMemVirtualAlloc`
  - `crates/victory-gpu/src/watch.rs`: `kernel_written`, `ask_once`, `ask_ahead_held`, `ask_rest`, `asks`/`writes`, `reset_found`
- **Mechanism:**
  - Non-placeholder allocations in `XMemVirtualAlloc` set `MEM_WRITE_WATCH` (`0x20_0000`) and call `victory_gpu::title_memory_allocated`.
  - If the console `0x400` write-combined bit is set, `xmem` also calls `victory_gpu::title_memory_write_combined` -> `shadow::WRITE_COMBINED`.
  - Before a submission executes, `Host::submit` gathers all `Step::Refresh` spans into `ranges` and calls `watch::ask_once(&ranges)` (when `VICTORY_ASK_ONCE != 0`).
  - `kernel_written(first, last)` calls Win32 `GetWriteWatch` (with `WRITE_WATCH_FLAG_RESET` unless `VICTORY_ASK_NORESET=1`, which uses `reset_found` -> `ResetWriteWatch`) to retrieve dirty 4 KiB pages, folding them into 64 KiB console pages (`PAGE = 64 << 10`) with a 16-bit dirty sub-page mask (`PARTS = 16`, `KERNEL_PAGE = 4096`).
  - Dirty pages are recorded in the sharded journal `Notes([RwLock<Shard>; 64])`, where each `Shard` maps `page -> asking_seq` (`BTreeMap<usize, u64>`) and per-4 KiB part timestamps (`HashMap<usize, [u64; 16]>`).

### B. Physical-Page Section Views (`SEC_RESERVE` + Read-Only Guards + VEH)
- **File & Functions:**
  - `crates/victory-hle/src/modules/xmem.rs`: `Section` (`window`, `commit_shown`), `Physical` (`views`, `holes`, `slice_at`), `Pages`, `Shown`, `XMemVirtualAlloc` (`MEM_RESERVE_PLACEHOLDER`), `map_alias`, `map_aliases`.
  - `crates/victory-gpu/src/watch.rs`: `guard`, `open_faulted`, `put_beside`, `guards_any`, `install` (`on_write`), `title_memory_remapping`, `title_memory_remapped`, `title_memory_unmapping`, `views_mapped`.
  - `crates/victory-gpu/src/inplace.rs`: `beside_page`, `shown_elsewhere`.
- **Mechanism:**
  - Windows `MEM_WRITE_WATCH` cannot be used on `MapViewOfFile` section views (`SEC_RESERVE` placeholders). Instead, `watch::guard` marks every 64 KiB block (and all aliased virtual views mapping the same physical page, tracked via `PROTECTED`, `VIEWS`, `PUBLISHED` bitsets in `watch::Bits`) as `PAGE_READONLY`.
  - When title code writes to a guarded block, the CPU raises `EXCEPTION_ACCESS_VIOLATION` (`WRITE = 1`), caught by the Vectored Exception Handler `watch::install` -> `on_write`.
  - `on_write` either delegates to `titlewrite::store` (see below) or calls `open_faulted(at)` to restore `PAGE_READWRITE` across all views of the physical page and record the block dirty in `Notes`.
  - DirectStorage (`crates/victory-hle/src/modules/dstorage.rs`) and file I/O (`files.rs`, `xmem.rs`) bypass or notify guards using `kernel_writing` / `kernel_will_write` / `title_memory_written` and `Section::window`.

### C. Side-Channel Writes (`titlewrite` + `inplace`)
- **File & Functions:**
  - `crates/victory-gpu/src/titlewrite.rs`: `import`, `copy`, `shift`, `set`, `copied`, `put`, `in_pieces`, `store`, `learn`, `SITES`, `LEARNED`.
  - `crates/victory-gpu/src/titlewrite/decode.rs`: `decode::store`, `Store`, `Op`, `Alu`, `Register`.
  - `crates/victory-hle/src/host.rs`: binds `memcpy`, `memmove`, `memset` through `victory_gpu::titlewrite::import`.
- **Mechanism:**
  - Changing page protections (`VirtualProtect`) costs ~5 us + TLB synchronization per fault.
  - When `VICTORY_COPY_BESIDE=1` (`copies_on()`), `titlewrite::copied` / `in_pieces` intercepts `memcpy`/`memmove`/`memset` touching `watch::guards_any(at, len)`, skips no-op writes (`same`), and calls `watch::put_beside(at / BLOCK, 1, ...)`.
  - When `VICTORY_STORE_BESIDE=1` (`stores_on()`), `titlewrite::store` decodes the faulting x86-64 instruction via `decode::store(&code, context)`, checks site sparsity (`SITES`), ignores no-op stores (`watch::nothing_put` + `learn`), and calls `watch::put_beside(store.at / BLOCK, A_STORE, ...)`.
  - `watch::put_beside` writes through an unguarded alias view returned by `inplace::beside_page(block * BLOCK)` up to a per-block weight cap (`MOST = 32`, `A_STORE = 8`), marking `BESIDE` and clearing `PUBLISHED` without touching page protections.

### Key Subsystem 1 Symbols Summary
| Component | File | Key Structs / Statics | Hot-Path Functions |
| :--- | :--- | :--- | :--- |
| Virtual & physical allocator | `crates/victory-hle/src/modules/xmem.rs` | `Section`, `Physical`, `Pages`, `Shown` | `XMemVirtualAlloc`, `Section::window`, `map_alias` |
| Dirty-page journal & VEH | `crates/victory-gpu/src/watch.rs` | `Notes`, `Shard`, `Journal`, `Ahead`, `Bits`, `Guards` | `ask_once`, `kernel_written`, `writes`, `on_write`, `open_faulted`, `put_beside` |
| Faulting store / copy bypass | `crates/victory-gpu/src/titlewrite.rs` | `SITES`, `LEARNED`, `DONE` | `import`, `copied`, `in_pieces`, `put`, `store` |
| x86-64 store decoder | `crates/victory-gpu/src/titlewrite/decode.rs` | `Store`, `Op`, `Alu`, `Register` | `decode::store` |
| DirectStorage write hooks | `crates/victory-hle/src/modules/dstorage.rs` | — | `kernel_writing`, `kernel_will_write`, `title_memory_written` |

---

## 3. Subsystem 2: Indexed Textures — Upload, Hashing, and Re-upload (`draw` / `descriptor` / `texture` / `residency`)

Modern Xbox Series titles access most textures via bindless / descriptor-heap indexing (`ResourceDescriptorHeap[idx]`) rather than root tables. Because the runner cannot know upfront which draw will sample a given descriptor slot, it maintains a host mirror heap (`HostHeap`) and a prioritized upload queue (`TextureQueue`).

### A. Slot Enqueueing & Prioritization
- **File & Structs:** `crates/victory-gpu/src/descriptor/host.rs`: `HostHeap`, `TextureQueue`, `Waiting`, `TextureRecheck`.
- **Mechanism:**
  - Descriptor writes into placed/shader texture slots enqueue into `TextureQueue::slots` (`TextureQueue::written`).
  - `State::heap_textures` (`crates/victory-gpu/src/draw.rs`) refreshes queue state via `texture_slots_room`, `texture_slots_remapped`, `texture_slots_bake_written`, `texture_slots_short`, `texture_views_remade`, `texture_slots_flip`, and `texture_slots_waiting`, then calls `host.texture_slots_due(frame, max)` (4096 slots/pass normally, `1 << 16` during bakes).
  - `TextureQueue::due` prioritizes slots previously inspected (`looks > 0 || mapped > 0`), then alternates newest-written and oldest-written fresh slots so on-screen assets are not starved behind a multi-thousand-slot streaming backlog.

### B. Per-Frame Staging Budget & Host Memory Admission
- **File & Functions:** `crates/victory-gpu/src/draw.rs` (`State::heap_textures`, `staging_budget_per_frame`), `crates/victory-gpu/src/residency.rs` (`admit_texture_pass`, `allow_staging_growth`, `prefetch_limit`, `limited_host_ram`, `pressured`, `critical_commit`).
- **Mechanism:**
  - `staging_budget_per_frame` selects `96 MiB` (<= 6 GiB VRAM), `192 MiB` (<= 12 GiB VRAM — RTX 3070 8 GB default), `256 MiB` (> 12 GiB), or `384 MiB` (>= 20 GiB).
  - Because `residency::limited_host_ram()` triggers whenever `ullTotalPhys <= 32 GiB` (**always true on a 16 GB RAM system**), `per_frame` is clamped to `128 MiB` unless `VICTORY_TEXTURE_STAGE_MB` is explicitly set. During a backlog (`on_time >= 1024`), `VICTORY_TEXTURE_CATCHUP` triples both the byte budget and time cap (`VICTORY_TEXTURE_STAGE_MS`, default `250 ms`).
  - `residency::prefetch_limit` further caps non-bake passes to `64 MiB` when `pressured()` or `limited && staging >= 1 GiB`, and to `16 MiB` under `critical_commit()` (`< 1536 MiB` available commit or within 500 ms of `E_OUTOFMEMORY`).
  - Before allocating/mirroring a slot, `admit_texture_pass(required)` enforces a `512 MiB` commit reserve (`256 MiB` for bakes); `allow_staging_growth` requires `1024 MiB` commit reserve to commit new 64 MiB staging pool blocks.

### C. Hashing, Fingerprinting & Re-upload Paths
- **File & Functions:**
  - `crates/victory-gpu/src/texture.rs`: `digest`, `Digest`, `fingerprint`, `unchanged`, `upload_from`, `record_upload`, `unstage`, `mapped_bytes`, `Staging`.
  - `crates/victory-gpu/src/texture/ahead.rs`: `take`, `send`, `Job`, `Worker`.
  - `crates/victory-gpu/src/draw.rs`: `State::heap_textures`, `RECHECK_FRAMES`, `next_texture_recheck`.
- **Mechanism:**
  1. **Fast Non-Cryptographic Hash (`texture::digest`):** 128-bit folded multiplication over 64-byte chunks (`Digest(u128)`), replacing BLAKE3 on the hot path.
  2. **Content Deduplication (`texture::unchanged`, `VICTORY_TEXTURE_SAME`):** Before uploading a non-tabled texture, `unchanged(resource, first)` reads the mapped title bytes and compares `digest(read)` against `copy.holds` (the last uploaded `Digest`). Matches increment `HEAP_TEXTURES_SAME` and skip detiling/staging.
  3. **Upload Execution:**
     - Initial uploads (`pool::fresh` + `VICTORY_UPLOAD_AHEAD=1`) can run asynchronously via `texture::ahead::take` / `ahead::send` on a dedicated copy queue (`texture/ahead.rs`) and publish the descriptor once the fence completes (`texture_slot_show_ahead` / `texture_slot_show_after`).
     - Otherwise, `draw::readable` -> `texture::upload_from` detiles/stages the texture into `Staging` and records `record_upload` on the `HostList`.
     - After recording an indexed texture upload, `texture::unstage(resource)` frees the staging entry (unless `tabled`, where draws also sample it via descriptor tables and require persistent staging).
  4. **Post-Upload Recheck & Re-upload (`RECHECK_FRAMES = [4, 12, 40, 120, 400]`):**
     - Because the title sometimes writes texture descriptors before streaming or painting texture bytes in-place (especially across aliased section views), `heap_textures` schedules `TextureRecheck` using `texture::fingerprint(address, bytes)` (hashing <= 48 KiB: full buffer or 16 KiB each at start/middle/end via `host::copy_mapped`).
     - At each scheduled frame (`4, +12, +40, +120, +400`), `heap_textures` recomputes `fingerprint`. If it differs:
       - Logs `"a texture picked by index changed after its upload with nothing to tell of it: uploaded again"` (first 200 times, then every 1000th).
       - Marks `changed_in_place = true` (which keeps polling every 400 frames indefinitely, or every 1 frame while `recheck_soon()` triggers) and re-runs the full upload path.

### Key Subsystem 2 Symbols Summary
| Component | File | Key Structs / Statics | Hot-Path Functions |
| :--- | :--- | :--- | :--- |
| Indexed pass & recheck loop | `crates/victory-gpu/src/draw.rs` | `RECHECK_FRAMES`, `HEAP_TEXTURES*` | `State::heap_textures`, `staging_budget_per_frame`, `next_texture_recheck`, `readable` |
| Queue & recheck state | `crates/victory-gpu/src/descriptor/host.rs` | `HostHeap`, `TextureQueue`, `Waiting`, `TextureRecheck` | `TextureQueue::written`, `TextureQueue::due`, `texture_slot_checked`, `texture_slot_recheck` |
| Hashing, detiling & staging | `crates/victory-gpu/src/texture.rs` | `Staging`, `Last`, `Digest` | `digest`, `fingerprint`, `unchanged`, `upload_from`, `unstage`, `mapped_bytes` |
| Async texture copy queue | `crates/victory-gpu/src/texture/ahead.rs` | `Job`, `Worker`, `Queue` | `take`, `send`, `drain` |
| Host RAM / commit admission | `crates/victory-gpu/src/residency.rs` | `PRESSURED`, `AVAILABLE_COMMIT`, `RETRY_UPLOAD_AT` | `admit_texture_pass`, `allow_staging_growth`, `prefetch_limit`, `refresh` |

---

## 4. Subsystem 3: VRAM Budgets & Staging Buffers on 8 GB NVIDIA GPUs

An Xbox Series X title budgets for ~10 GiB GPU-optimal memory (`dxgi.rs`). On an **8 GB RTX 3070** under Windows WDDM, usable `DXGI_MEMORY_SEGMENT_GROUP_LOCAL` budget is typically ~7.1–7.3 GiB. Exceeding `Budget` forces WDDM to demote resources to `DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL` (system RAM over PCIe), collapsing frame rates.

### A. Adapter Memory Accounting & Reporting
- **`crates/victory-gpu/src/dxgi.rs` (`adapter_description`):** Reports `console::current().title_memory()` (`SeriesX` vs `SeriesS` split) as `dedicated_video_memory` / `shared_system_memory` to the title.
- **`crates/victory-gpu/src/host.rs` (`Host::video_memory`, `Host::video_memory_groups`, `planned_card_budget`):** Queries `IDXGIAdapter3::QueryVideoMemoryInfo` for both `LOCAL` and `NON_LOCAL`. `planned_card_budget` honors `VICTORY_CARD_BUDGET_MB` (or subtracts 1 GiB under Wine; uses full WDDM `own.Budget` on Windows).

### B. Texture VRAM Admission (`crates/victory-gpu/src/resource.rs`)
- **`resource::room(memory)` & `resource::room_lately()`:**
  - Always admits up to `texture_floor_bytes` (`min(2 GiB, budget / 4)`, i.e. ~1.8 GiB on 8 GB).
  - Above the floor (unless `VICTORY_TEXTURE_BUDGET_MB` is set), admits new indexed textures only while:
    $$\text{used} - \text{pool::texture\_room}() + \text{shadow::card\_room\_kept}() + \text{resource::targets\_room\_kept}() < \left\lfloor \frac{\text{budget}}{100} \right\rfloor \times \text{room\_percent}()$$
  - **`targets_room_kept()`:** Reserves `VICTORY_CARD_ROOM_FOR_TARGETS_MB` (default `3072 MiB`, tuned to `2048 MiB` in `Play-VIctory-4GB.cmd`) minus currently live render targets/depth/UAV textures (`HOST_TEXTURES[1] - KINDS[1]`).
  - **`room_percent()`:** Default `90%` (`VICTORY_TEXTURE_ROOM_PERCENT`, clamped `50..=97`).
  - **Full-card fallbacks (`draw::heap_textures`):** When `!room`, already-resident slots (`reupload_when_full()`) and allocations fitting in existing free sub-blocks (`pool::fits_free` / `pool::only_free_pieces()`) still proceed; new textures are held via `texture_slot_held`.

### C. Buffer Copy VRAM Admission & Write-Combined Optimization (`crates/victory-gpu/src/shadow.rs`)
- **`default_card_limits_mb` / `card_limits`:**
  - For `budget <= 12 GiB` (covers RTX 3070 8 GB), default is `16 MiB` min buffer size / `512 MiB` max total card buffer copies.
  - Tuned `Play-VIctory-4GB.cmd` overrides to `VICTORY_CARD_BUFFERS_MIN_KB=64` and `VICTORY_CARD_BUFFERS_MB=1024`.
- **`card_for`:**
  - Checks total VRAM headroom: `used + size <= budget / 100 * hundredths` (`97%` when `VICTORY_CARD_ROOM_FOR_BUFFERS=1`, else `80%`). Refusals are recorded in `CARD_REFUSED` so `card_room_kept()` releases unallocated reserve.
  - Checks quota under `CARD_ADMISSION` via `card_reserved_bytes`: reserves `min(most / 8, 64 MiB)` exclusively for large buffers (`>= 16 MiB` logical length) so small 64 KiB+ buffers do not crowd out critical large compute/upscaler scratch buffers (`docs/buffer-admission-performance.md`), then calls `host.uav_buffer(size)` outside the lock.
- **Write-Combined Writeback Bypass (`wc_no_back`):**
  - `VICTORY_WC_NO_BACK=1` + `VICTORY_WC_NO_BACK_MIN_KB=1024` skips GPU compare/fetch/merge back to title memory for GPU copies of write-combined buffers `>= 1 MiB` (saving ~360 MB/frame of compare/copyback traffic).

### D. Pooled VRAM Blocks & Host Staging Buffers (`pool.rs`, `host.rs`, `upload.rs`)
- **`crates/victory-gpu/src/pool.rs`:**
  - `TEXTURES: Pool<TextureBlock>` sub-allocates title-filled textures from `VICTORY_TEXTURE_BLOCK_MB` (default `64 MiB`, configurable power of 2 in `4..=64`) committed VRAM blocks (`Placed` / block sub-allocation).
  - `STAGING: Pool<Upload>` sub-allocates upload-heap staging slices from `64 MiB` host upload blocks (`D3D12_HEAP_TYPE_UPLOAD`).
  - `pool::room(memory)` & `kept_for(budget)`: when `< 85%` VRAM used and not `residency::pressured()`, keeps up to `budget / 10 / 64 MiB` (clamped `2..=64`; ~11 blocks / ~704 MiB on an 8 GB card) empty blocks cached to avoid `CreateCommittedResource` overhead (~310 us/alloc). Above `85%` VRAM or under host pressure, `SPARES` drops to `2` blocks (and `STAGING` drops to `1` block under pressure, `0` under `critical_commit()`).
  - Freed pieces wait a ~2-second quarantine (`Resting` / `Ripe`) before reuse so no in-flight GPU list references them.
- **`crates/victory-gpu/src/host.rs` & `upload.rs`:**
  - `Host::upload_buffer(size)`: creates committed `D3D12_HEAP_TYPE_UPLOAD` buffers; catches `E_OUTOFMEMORY` (`0x8007000E`) via `residency::allocation_error` to pause staging for 500 ms.
  - `upload::Upload`: allocates `MEM_WRITE_WATCH` 4 MiB arenas in `[4 GiB, 2^37)` (`upload::reserve`) for 40-bit shader-addressable command-list uploads.
  - `host::sweep()`: runs every 1 second inside `submit` to refresh `residency`, trim `pool`, and release idle `shadow`, `texture`, and `resource` allocations.

### Key Subsystem 3 Symbols Summary
| Component | File | Key Structs / Statics | Hot-Path Functions |
| :--- | :--- | :--- | :--- |
| DXGI budget & upload alloc | `crates/victory-gpu/src/host.rs` | `Host`, `Meter`, `RETIRED` | `video_memory`, `planned_card_budget`, `upload_buffer`, `sweep` |
| Texture VRAM budget | `crates/victory-gpu/src/resource.rs` | `HOST_TEXTURES`, `KINDS`, `TWINS` | `room`, `room_lately`, `targets_room_kept`, `texture_floor_bytes`, `let_go_idle` |
| Buffer VRAM admission & WC | `crates/victory-gpu/src/shadow.rs` | `CARD_BYTES`, `CARD_RESERVED`, `CARD_REFUSED`, `WRITE_COMBINED` | `card_for`, `card_limits`, `card_reserved_bytes`, `card_room_kept`, `wc_no_back` |
| VRAM & staging block pools | `crates/victory-gpu/src/pool.rs` | `Pool`, `Block`, `Piece`, `StagingPiece`, `TEXTURES`, `STAGING` | `room`, `spares`, `kept_for`, `staging`, `fits_free`, `only_free_pieces`, `texture_room` |
| 40-bit list upload arenas | `crates/victory-gpu/src/upload.rs` | `Upload`, `Arena`, `ARENAS` | `Upload::new`, `reserve`, `gap` |
