//! Host-memory admission for speculative texture work and reusable upload storage.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::ProcessStatus::{
    K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static CRITICAL_PRESSURE: AtomicBool = AtomicBool::new(false);
static SHARED_PRESSURED: AtomicBool = AtomicBool::new(false);
static SHARED_CRITICAL: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);
static WORKING_SET: AtomicU64 = AtomicU64::new(0);
static PRIVATE_BYTES: AtomicU64 = AtomicU64::new(0);
static FREE_PHYS: AtomicU64 = AtomicU64::new(u64::MAX);

fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

fn process_memory_bytes() -> Option<(u64, u64)> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: `PROCESS_MEMORY_COUNTERS_EX` starts with `PROCESS_MEMORY_COUNTERS`
    // and `cb` identifies the extended struct size to `GetProcessMemoryInfo`.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    } != 0;
    ok.then_some((counters.WorkingSetSize as u64, counters.PrivateUsage as u64))
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(status.ullAvailPageFile, Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || (!bake && critical_pressure()) {
        return false;
    }
    // Under host memory pressure no new staging blocks outside the bake:
    // they are the PC's memory, which is what ran out (#150).
    if pressured() && !bake {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
}

#[cfg(test)]
fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    next_pressure_for(was, false, physical, commit, 0, 0)
}

fn next_pressure_for(
    was: bool,
    limited: bool,
    physical: u64,
    commit: u64,
    working_set: u64,
    private_bytes: u64,
) -> bool {
    if limited {
        if was {
            physical < 5500 * MIB
                || commit < 5500 * MIB
                || working_set > 8500 * MIB
                || private_bytes > 9500 * MIB
        } else {
            physical < 4500 * MIB
                || commit <= 4 * GIB
                || working_set > 9500 * MIB
                || private_bytes > 10_500 * MIB
        }
    } else if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

fn next_critical_for(
    was: bool,
    limited: bool,
    physical: u64,
    commit: u64,
    working_set: u64,
    private_bytes: u64,
) -> bool {
    if limited {
        if was {
            physical < 3600 * MIB
                || commit < 3072 * MIB
                || working_set > 10_000 * MIB
                || private_bytes > 10_500 * MIB
        } else {
            physical < 2800 * MIB
                || commit < 2048 * MIB
                || working_set > 11_000 * MIB
                || private_bytes > 11_500 * MIB
        }
    } else if was {
        physical < 2560 * MIB || commit < 2560 * MIB
    } else {
        physical < 1536 * MIB || commit < 1536 * MIB
    }
}

fn next_shared_pressure(
    was_pressured: bool,
    was_critical: bool,
    limited: bool,
    shared_budget: u64,
    shared_used: u64,
) -> (bool, bool) {
    if shared_budget == 0 {
        return (false, false);
    }
    let pct = (u128::from(shared_used) * 100 / u128::from(shared_budget)) as u64;
    let (crit_hi, crit_lo, press_hi, press_lo) = if limited {
        // On 16 GB hosts, WDDM shared budget is ~8 GiB while non-shared base
        // commit reaches ~9 GiB, so 80-88% shared would hit 15+ GiB commit.
        (40, 34, 32, 26)
    } else {
        (88, 82, 80, 72)
    };
    let critical = if was_critical { pct >= crit_lo } else { pct >= crit_hi };
    let pressured = critical || if was_pressured { pct >= press_lo } else { pct >= press_hi };
    (pressured, critical)
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    let limited = limited_host_ram();
    if let Some([_, _, shared_budget, shared_used]) = crate::host::host().and_then(|h| h.video_memory()) {
        let was_sp = SHARED_PRESSURED.load(Ordering::Relaxed);
        let was_sc = SHARED_CRITICAL.load(Ordering::Relaxed);
        let (sp, sc) = next_shared_pressure(was_sp, was_sc, limited, shared_budget, shared_used);
        SHARED_PRESSURED.store(sp, Ordering::Relaxed);
        SHARED_CRITICAL.store(sc, Ordering::Relaxed);
        if sc && !was_sc {
            tracing::warn!(
                shared_mb = shared_used >> 20,
                shared_budget_mb = shared_budget >> 20,
                limited_ram = limited,
                "WDDM shared GPU memory critical: trimming pools and flushing retired buffers"
            );
        }
    }
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, status.ullAvailPageFile);
    let (working_set, private_bytes) = process_memory_bytes().unwrap_or((0, 0));
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    FREE_PHYS.store(physical, Ordering::Relaxed);
    AVAILABLE_COMMIT.store(commit, Ordering::Relaxed);
    if working_set > 0 {
        WORKING_SET.store(working_set, Ordering::Relaxed);
    }
    if private_bytes > 0 {
        PRIVATE_BYTES.store(private_bytes, Ordering::Relaxed);
    }
    let was = PRESSURED.load(Ordering::Relaxed);
    let pressure = next_pressure_for(was, limited, physical, commit, working_set, private_bytes);
    let was_critical = CRITICAL_PRESSURE.load(Ordering::Relaxed);
    let critical = next_critical_for(was_critical, limited, physical, commit, working_set, private_bytes);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                process_ws_mib = working_set >> 20,
                process_private_mib = private_bytes >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                process_ws_mib = working_set >> 20,
                process_private_mib = private_bytes >> 20,
                "host memory pressure cleared"
            );
        }
    }
    if critical != was_critical {
        CRITICAL_PRESSURE.store(critical, Ordering::Relaxed);
        if critical {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                process_ws_mib = working_set >> 20,
                process_private_mib = private_bytes >> 20,
                "critical host memory pressure: aggressively reclaiming idle caches and scratch buffers"
            );
        } else {
            tracing::info!(
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                process_ws_mib = working_set >> 20,
                process_private_mib = private_bytes >> 20,
                "critical host memory pressure cleared"
            );
        }
    }
}

/// Latest `(working_set, private_usage, free_phys, avail_commit)` in bytes.
pub(crate) fn process_telemetry() -> Option<(u64, u64, u64, u64)> {
    let mut ws = WORKING_SET.load(Ordering::Relaxed);
    let mut private = PRIVATE_BYTES.load(Ordering::Relaxed);
    if ws == 0
        && let Some((sampled_ws, sampled_private)) = process_memory_bytes()
    {
        ws = sampled_ws;
        private = sampled_private;
        WORKING_SET.store(ws, Ordering::Relaxed);
        PRIVATE_BYTES.store(private, Ordering::Relaxed);
    }
    let mut free_phys = FREE_PHYS.load(Ordering::Relaxed);
    let mut avail_commit = AVAILABLE_COMMIT.load(Ordering::Relaxed);
    if free_phys == u64::MAX
        && let Some(status) = memory_status()
    {
        free_phys = status.ullAvailPhys;
        avail_commit = status.ullAvailPageFile;
        FREE_PHYS.store(free_phys, Ordering::Relaxed);
        AVAILABLE_COMMIT.store(avail_commit, Ordering::Relaxed);
    }
    (ws > 0 && free_phys != u64::MAX).then_some((ws, private, free_phys, avail_commit))
}

/// Opt-in process working-set trim (`VICTORY_TRIM_WS=1`). Off by default:
/// `K32EmptyWorkingSet` evicts active private GPU/CPU pages straight to `C:\pagefile.sys`
/// without lowering Private Commit, inducing heavy pagefile write/read thrashing.
pub(crate) fn trim_working_set() {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("VICTORY_TRIM_WS").is_some_and(|v| v == "1")) {
        return;
    }
    if !limited_host_ram() || !pressured() {
        return;
    }
    static TRIMMING: AtomicBool = AtomicBool::new(false);
    static LAST_TRIM_MS: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let cooldown = if critical_pressure() { 5_000 } else { 15_000 };
    let last = LAST_TRIM_MS.load(Ordering::Relaxed);
    if now < last.saturating_add(cooldown) || TRIMMING.swap(true, Ordering::AcqRel) {
        return;
    }
    LAST_TRIM_MS.store(now, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name("victory-ws-trim".into())
        .spawn(|| {
            // SAFETY: empties trimmable standby/mapped pages in our own process working set.
            unsafe {
                let _ = K32EmptyWorkingSet(GetCurrentProcess());
            }
            TRIMMING.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        TRIMMING.store(false, Ordering::Release);
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
        || SHARED_PRESSURED.load(Ordering::Relaxed)
        || SHARED_CRITICAL.load(Ordering::Relaxed)
}

pub(crate) fn critical_pressure() -> bool {
    CRITICAL_PRESSURE.load(Ordering::Relaxed) || SHARED_CRITICAL.load(Ordering::Relaxed)
}

/// True when OS commit headroom is critically low (< 1.5 GiB), an allocation
/// just failed with `E_OUTOFMEMORY`, or process/host RAM entered critical pressure.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB || critical_pressure()
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn limited_ram_triggers_early_pressure_and_critical_tiers() {
        assert!(next_pressure_for(false, true, 4499 * MIB, 12 * GIB, 7000 * MIB, 0));
        assert!(next_pressure_for(false, true, 6 * GIB, 12 * GIB, 9501 * MIB, 0));
        assert!(next_pressure_for(false, true, 6 * GIB, 12 * GIB, 2500 * MIB, 10_501 * MIB));
        assert!(!next_pressure_for(false, true, 4600 * MIB, 12 * GIB, 9000 * MIB, 10_000 * MIB));
        assert!(next_pressure_for(true, true, 5400 * MIB, 12 * GIB, 8000 * MIB, 0));
        assert!(next_pressure_for(true, true, 6000 * MIB, 12 * GIB, 8600 * MIB, 0));
        assert!(next_pressure_for(true, true, 6000 * MIB, 12 * GIB, 2500 * MIB, 9501 * MIB));
        assert!(!next_pressure_for(true, true, 5500 * MIB, 5500 * MIB, 8500 * MIB, 9500 * MIB));

        assert!(next_critical_for(false, true, 2799 * MIB, 12 * GIB, 8000 * MIB, 0));
        assert!(next_critical_for(false, true, 6000 * MIB, 12 * GIB, 11_001 * MIB, 0));
        assert!(next_critical_for(false, true, 6000 * MIB, 12 * GIB, 2500 * MIB, 11_501 * MIB));
        assert!(!next_critical_for(false, true, 3000 * MIB, 12 * GIB, 10_500 * MIB, 11_000 * MIB));
        assert!(next_critical_for(true, true, 3500 * MIB, 12 * GIB, 9000 * MIB, 0));
        assert!(next_critical_for(true, true, 6000 * MIB, 12 * GIB, 2500 * MIB, 10_501 * MIB));
        assert!(!next_critical_for(true, true, 3600 * MIB, 3072 * MIB, 10_000 * MIB, 10_500 * MIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn shared_gpu_memory_pressure_uses_tier_thresholds_with_hysteresis() {
        assert_eq!(next_shared_pressure(false, false, false, 0, 100), (false, false));
        assert_eq!(next_shared_pressure(false, false, false, 100, 79), (false, false));
        assert_eq!(next_shared_pressure(false, false, false, 100, 80), (true, false));
        assert_eq!(next_shared_pressure(true, false, false, 100, 72), (true, false));
        assert_eq!(next_shared_pressure(true, false, false, 100, 71), (false, false));
        assert_eq!(next_shared_pressure(false, false, false, 100, 88), (true, true));
        assert_eq!(next_shared_pressure(true, true, false, 100, 82), (true, true));
        assert_eq!(next_shared_pressure(true, true, false, 100, 81), (true, false));

        // 16 GB limited-RAM hosts trigger shared pressure earlier (32% / 40%).
        assert_eq!(next_shared_pressure(false, false, true, 100, 31), (false, false));
        assert_eq!(next_shared_pressure(false, false, true, 100, 32), (true, false));
        assert_eq!(next_shared_pressure(true, false, true, 100, 26), (true, false));
        assert_eq!(next_shared_pressure(true, false, true, 100, 25), (false, false));
        assert_eq!(next_shared_pressure(false, false, true, 100, 40), (true, true));
        assert_eq!(next_shared_pressure(true, true, true, 100, 34), (true, true));
        assert_eq!(next_shared_pressure(true, true, true, 100, 33), (true, false));
    }
}
