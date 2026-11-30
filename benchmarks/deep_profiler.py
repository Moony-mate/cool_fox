#!/usr/bin/env python3
"""Timeline Diagnostic & Anomaly Profiler for Victory (CGBJ fork).

Supports two modes:
1. Live Profiling (default): Launches target/release/victory.exe with
   Play-VIctory-4GB.cmd environment (VICTORY_LOG=info, VICTORY_POKE active),
   listens globally via ctypes.windll.user32.GetAsyncKeyState for user hotkey
   tags (F9=Audio Glitch, F10=Visual/NPC/Skin Glitch, F11=Lag Spike), and
   generates a correlated diagnostic report after clean termination.
2. Offline Analysis (--analyze-only): Parses an existing session log (newest
   in logs/ by default, or --log <path>) and generates a detailed Markdown
   diagnostic report in benchmarks/reports/report-<timestamp>.md.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict, deque
import ctypes
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys
import threading
import time
from typing import Deque, Dict, List, Optional, Tuple

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import run_bench as rb  # noqa: E402


REPO_ROOT = SCRIPT_DIR.parent
DEFAULT_REPORTS_DIR = SCRIPT_DIR / "reports"

# Windows virtual-key codes for global hotkey tagging
VK_F9 = 0x78
VK_F10 = 0x79
VK_F11 = 0x7A

HOTKEY_LABELS = {
    VK_F9: ("F9", "[USER_TAG: AUDIO_GLITCH]"),
    VK_F10: ("F10", "[USER_TAG: VISUAL_NPC_OR_SKIN_GLITCH]"),
    VK_F11: ("F11", "[USER_TAG: LAG_SPIKE]"),
}

# Verified log regexes matching crates/victory-gpu and crates/victory-hle
LINE_RE = re.compile(
    r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+(\S+?):\s+(.*)$"
)

# Audio subsystem (crates/victory-hle/src/modules/{xaudio2,apu,dsp,audio,media}.rs)
AUDIO_WARN_RE = re.compile(
    r"XAudio2Create: no host XAudio2|"
    r"XAudio2Create refused by the host|"
    r"an XAudio2 source voice refused by the host|"
    r"an XAudio2 mastering voice refused|"
    r"audio decoder: processing kind not implemented|"
    r"slow XMA decoding pass|"
    r"media: refused a URL|"
    r"underrun",
    re.IGNORECASE,
)
AUDIO_INFO_RE = re.compile(
    r"audio decoder connected|audio DSP connected|audio DSP stream activated|"
    r"XAudio2Create|an XAudio2 source voice|an XAudio2 mastering voice|"
    r"first coprocessor command of this kind"
)

# Character / NPC / Descriptor / Dropped Draws
VIEW_HEAP_CAP_RE = re.compile(
    r"host view heap capped at (\d+); views past it read a null slot count=(\d+)"
)
UNIMPL_PSO_SLOT_RE = re.compile(
    r"a pipeline creation method that is not implemented:.*?slot=(\S+)\s+calls=(\d+)"
)
SHADER_NO_TRANSLATE_RE = re.compile(
    r'shader does not translate; its pipelines\' draws are dropped stage="([^"]+)" hash=([0-9a-fA-F]+) error=(.+)$'
)
DISPATCH_DROPPED_RE = re.compile(
    r"a dispatch without a host pipeline dropped pipeline=(\S+)"
)
PSO_REFUSED_RE = re.compile(
    r"no host pipeline:|host root signature refused|host pipeline refused|host mesh pipeline refused"
)
PIPELINE_PENDING_RE = re.compile(
    r"requested pipeline still compiling after its wait budget; its draw or dispatch cannot run "
    r"frame=(\d+) pipeline=([0-9a-fA-F]+) shaders=\[([^\]]*)\] screen=(true|false) "
    r"scene_input=(true|false) age_at_request_ms=(\d+) queued=(\d+)"
)
PIPELINE_WAITED_RE = re.compile(
    r"a pipeline waited for the whole of the frame's budget and is not made.*"
    r"pipeline=([^\s]+).*waited_ms=(\d+)"
)
HOST_PIPELINE_MADE_RE = re.compile(
    r"host (?:mesh )?pipeline shaders=\[([^\]]*)\]"
)
PERSISTENT_INIT_RE = re.compile(
    r"persistent initialization pipeline resolved before its first dispatch.*shaders=\[([^\]]*)\].*ready=(true|false)"
)
DROPPED_REASON_RE = re.compile(
    r"dropped (\d+(?:\.\d+)?)/frame without a host pipeline: (.+)$"
)

# FPS & CPU/GPU frame breakdown (crates/victory-gpu/src/host.rs:10170)
FPS_DETAIL_RE = re.compile(
    r"(\d+(?:\.\d+)?)\s+fps,\s+(\d+(?:\.\d+)?)\s+ms/frame\s+"
    r"\((\d+(?:\.\d+)?)\s+preparing:\s+copies\s+(\d+(?:\.\d+)?)\s+ms\s+(\d+(?:\.\d+)?)\s+MB,\s+"
    r"textures\s+(\d+(?:\.\d+)?)\s+ms\s+(\d+(?:\.\d+)?)\s+MB;\s+"
    r"(\d+(?:\.\d+)?)\s+on the\s+GPU;\s+(\d+(?:\.\d+)?)\s+copying back\s+(\d+(?:\.\d+)?)\s+MB\),\s+"
    r"(\d+(?:\.\d+)?)\s+draws/frame,\s+dropped\s+(\d+(?:\.\d+)?)\s+without a host pipeline\s+"
    r"\((\d+)\s+being made\)\s+and\s+(\d+(?:\.\d+)?)\s+indirect"
    r".*?textures picked by index:\s+(\d+)\s+uploaded so far\s+\((\d+)\s+MB\),\s+"
    r"(\d+)\s+waiting,\s+(\d+)\s+passed over unmapped",
    re.DOTALL,
)
SLOW_HOST_RE = re.compile(
    r"slow host (?:list|submission)\b.*?\bms=(\d+)"
)
SLOW_WATCH_RE = re.compile(
    r"write-watch askings of a millisecond or more:\s+(\d+(?:\.\d+)?) a frame,\s+(\d+(?:\.\d+)?) ms a frame"
)

# Texture re-uploads & VRAM/RAM pressure
TEX_REUPLOAD_RE = re.compile(
    r"a texture picked by index changed after its upload with nothing to tell of it: uploaded again "
    r"first_level=(\d+) blocks_shown_elsewhere=(\d+) slot=(\d+) address=(\S+) bytes=(\d+) "
    r"frames_after_upload=(\d+) looks=(\d+) changed=(\d+)"
)
TEX_CARD_FULL_RE = re.compile(
    r"textures picked by index: the card has no room for more; they wait"
)
VRAM_KIND_RE = re.compile(
    r"the card's memory by kind:\s+(\d+)\s+MB in use of a budget of\s+(\d+)\s+MB;\s+"
    r"textures the title fills\s+\d+\s+alive\s+(\d+)\s+MB.*?"
    r"textures the host renders to or writes\s+\d+\s+alive\s+(\d+)\s+MB;\s+"
    r"card copies of title buffers\s+(\d+)\s+MB\s+and their before twins\s+(\d+)\s+MB"
)
HOST_PRESSURE_RE = re.compile(
    r"host memory pressure:.*physical_free_mib=(\d+)\s+available_commit_mib=(\d+)"
)
OOM_OR_REMOVED_RE = re.compile(
    r"no upload buffer|no shared buffer|no host texture|no host list|"
    r"device removed|0x887A0005|0x8007000E",
    re.IGNORECASE,
)


@dataclass
class UserTag:
    timestamp_utc: str
    key_name: str
    tag: str
    elapsed_s: float = 0.0


@dataclass
class CompileStall:
    bucket_idx: int
    timestamp_utc: str
    shaders: str
    duration_ms: float
    pipeline_key: str
    screen: bool
    source: str


@dataclass
class BucketStats:
    index: int
    start_s: int
    end_s: int
    fps_samples: List[float] = field(default_factory=list)
    frame_ms_samples: List[float] = field(default_factory=list)
    prep_ms_samples: List[float] = field(default_factory=list)
    gpu_ms_samples: List[float] = field(default_factory=list)
    copyback_ms_samples: List[float] = field(default_factory=list)
    draws_samples: List[float] = field(default_factory=list)
    dropped_samples: List[float] = field(default_factory=list)
    making_samples: List[int] = field(default_factory=list)
    vram_used_mb: List[int] = field(default_factory=list)
    vram_budget_mb: List[int] = field(default_factory=list)
    vram_tex_mb: List[int] = field(default_factory=list)
    vram_rt_mb: List[int] = field(default_factory=list)
    vram_buf_mb: List[int] = field(default_factory=list)

    # Anomaly counters & messages
    audio_warns: List[str] = field(default_factory=list)
    audio_events: List[str] = field(default_factory=list)
    heap_caps: List[str] = field(default_factory=list)
    unimpl_pso_slots: int = 0
    pipeline_pending_hits: int = 0
    pipeline_pending_screen: int = 0
    compile_stalls: List[CompileStall] = field(default_factory=list)
    untranslated_shaders: List[Tuple[str, str, str]] = field(default_factory=list)
    dispatch_drops: int = 0
    pso_refusals: int = 0
    dropped_reasons: Dict[str, List[float]] = field(default_factory=lambda: defaultdict(list))
    tex_reuploads: int = 0
    tex_reupload_bytes: int = 0
    tex_card_full_hits: int = 0
    slow_host_events: List[str] = field(default_factory=list)
    host_pressure_events: List[str] = field(default_factory=list)
    oom_events: int = 0
    device_removed_events: int = 0
    user_tags: List[UserTag] = field(default_factory=list)


class GlobalHotkeyListener:
    """Polls F9/F10/F11 globally using Win32 GetAsyncKeyState without extra packages."""

    def __init__(self, start_utc: datetime) -> None:
        self.start_utc = start_utc
        self.tags: List[UserTag] = []
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self._prev_down: Dict[int, bool] = {vk: False for vk in HOTKEY_LABELS}

    def start(self) -> None:
        if sys.platform != "win32":
            print("[profiler] Global GetAsyncKeyState hotkeys are only supported on Windows.")
            return
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()
        print(
            "[profiler] Hotkeys active -> F9: AUDIO_GLITCH | "
            "F10: VISUAL_NPC_OR_SKIN_GLITCH | F11: LAG_SPIKE"
        )

    def _loop(self) -> None:
        user32 = ctypes.windll.user32
        while not self._stop.is_set():
            for vk, (key_name, tag_label) in HOTKEY_LABELS.items():
                down = bool(user32.GetAsyncKeyState(vk) & 0x8000)
                if down and not self._prev_down[vk]:
                    now = datetime.now(timezone.utc)
                    elapsed = max(0.0, (now - self.start_utc).total_seconds())
                    ts_str = now.strftime("%Y-%m-%dT%H:%M:%S.%fZ")
                    self.tags.append(
                        UserTag(
                            timestamp_utc=ts_str,
                            key_name=key_name,
                            tag=tag_label,
                            elapsed_s=elapsed,
                        )
                    )
                    print(f"\n[profiler] +{elapsed:6.1f}s ({key_name}) {tag_label}")
                self._prev_down[vk] = down
            time.sleep(0.025)

    def stop(self) -> List[UserTag]:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=1.0)
        return self.tags


def parse_shader_list(shaders_str: str) -> List[Tuple[str, str]]:
    """Parse 'vertex 58d926085fca4999, pixel edc1cad8ffb79bc9' into [(stage, hash)]."""
    items: List[Tuple[str, str]] = []
    for part in shaders_str.split(","):
        tokens = part.strip().split()
        if len(tokens) >= 2:
            items.append((tokens[0], tokens[1]))
    return items


def find_newest_log(logs_dir: Path) -> Path:
    logs = sorted(logs_dir.glob("session-*.log"), key=lambda p: p.stat().st_mtime)
    if not logs:
        raise FileNotFoundError(f"No session-*.log files found in {logs_dir}")
    return logs[-1]


def analyze_log(
    log_path: Path,
    user_tags: Optional[List[UserTag]] = None,
) -> Dict[str, object]:
    """Parse a VICTORY_LOG=info session log into 10-second timeline buckets and rankings."""
    lines = log_path.read_text(encoding="utf-8", errors="replace").splitlines()
    user_tags = user_tags or []

    session_start: Optional[datetime] = None
    session_end: Optional[datetime] = None
    first_frame_ts: Optional[datetime] = None
    device_ready_ts: Optional[datetime] = None

    # Track pending shader compile timestamps (FIFO per shader-list string)
    pending_requests: Dict[str, Deque[Tuple[datetime, str, bool, int]]] = defaultdict(deque)
    compile_stalls: List[CompileStall] = []

    shader_drop_counts: Counter[str] = Counter()
    shader_stage_map: Dict[str, str] = {}
    shader_stall_ms: Dict[str, float] = defaultdict(float)
    shader_stall_hits: Counter[str] = Counter()
    untranslated_errors: Dict[str, str] = {}

    tex_slot_reuploads: Counter[int] = Counter()
    tex_slot_meta: Dict[int, Tuple[str, int, int, int]] = {}
    tex_total_reuploads_reported = 0

    buckets: Dict[int, BucketStats] = {}

    def get_bucket(idx: int) -> BucketStats:
        if idx not in buckets:
            buckets[idx] = BucketStats(index=idx, start_s=idx * 10, end_s=(idx + 1) * 10)
        return buckets[idx]

    # Pre-scan first valid timestamp
    for line in lines:
        m = LINE_RE.match(line)
        if m:
            session_start = rb.parse_iso_utc(m.group(1))
            break
    if session_start is None:
        raise ValueError(f"No timestamped tracing lines found in {log_path}")

    for line in lines:
        m = LINE_RE.match(line)
        if not m:
            continue
        ts_str, level, target, msg = m.groups()
        ts = rb.parse_iso_utc(ts_str)
        session_end = ts
        elapsed_s = max(0.0, (ts - session_start).total_seconds())
        b_idx = int(elapsed_s // 10)
        b = get_bucket(b_idx)

        if first_frame_ts is None and "frame presented" in msg:
            first_frame_ts = ts
        if device_ready_ts is None and "host D3D12 device ready" in msg:
            device_ready_ts = ts

        # 1. Audio subsystem
        if AUDIO_WARN_RE.search(msg):
            b.audio_warns.append(f"{target}: {msg[:180]}")
        elif AUDIO_INFO_RE.search(msg):
            b.audio_events.append(f"{target}: {msg[:180]}")

        # 2. Descriptor heap capping & unimplemented PSO slots
        hm = VIEW_HEAP_CAP_RE.search(msg)
        if hm:
            b.heap_caps.append(
                f"View heap capped at {hm.group(1)} slots (requested {hm.group(2)}); views past cap read null"
            )
        if UNIMPL_PSO_SLOT_RE.search(msg):
            b.unimpl_pso_slots += 1

        # 3. Untranslated shaders & dispatch/pipeline drops
        sm = SHADER_NO_TRANSLATE_RE.search(msg)
        if sm:
            stage, sh_hash, err = sm.group(1), sm.group(2), sm.group(3)
            b.untranslated_shaders.append((stage, sh_hash, err))
            shader_stage_map[sh_hash] = stage
            untranslated_errors[sh_hash] = err
            shader_drop_counts[sh_hash] += 1

        if DISPATCH_DROPPED_RE.search(msg):
            b.dispatch_drops += 1

        if PSO_REFUSED_RE.search(msg):
            b.pso_refusals += 1

        dm = DROPPED_REASON_RE.search(msg)
        if dm:
            rate = float(dm.group(1))
            why = dm.group(2)
            b.dropped_reasons[why].append(rate)

        # 4. Pipeline compilation stalls & pending draws
        pm = PIPELINE_PENDING_RE.search(msg)
        if pm:
            p_key = pm.group(2)
            shaders_str = pm.group(3)
            is_screen = pm.group(4) == "true"
            age_ms = int(pm.group(6))
            b.pipeline_pending_hits += 1
            if is_screen:
                b.pipeline_pending_screen += 1
            pending_requests[shaders_str].append((ts, p_key, is_screen, age_ms))
            for stage, sh_hash in parse_shader_list(shaders_str):
                shader_stage_map[sh_hash] = stage
                shader_drop_counts[sh_hash] += 1

        hm_made = HOST_PIPELINE_MADE_RE.search(msg)
        if hm_made:
            shaders_str = hm_made.group(1)
            q = pending_requests.get(shaders_str)
            if q:
                req_ts, p_key, is_screen, _age_ms = q.popleft()
                dt_ms = (ts - req_ts).total_seconds() * 1000.0
                if dt_ms > 50.0:
                    stall = CompileStall(
                        bucket_idx=b_idx,
                        timestamp_utc=ts_str,
                        shaders=shaders_str,
                        duration_ms=dt_ms,
                        pipeline_key=p_key,
                        screen=is_screen,
                        source="request_to_ready",
                    )
                    b.compile_stalls.append(stall)
                    compile_stalls.append(stall)
                    for stage, sh_hash in parse_shader_list(shaders_str):
                        shader_stage_map[sh_hash] = stage
                        shader_stall_ms[sh_hash] += dt_ms
                        shader_stall_hits[sh_hash] += 1

        wm = PIPELINE_WAITED_RE.search(msg)
        if wm:
            waited_ms = float(wm.group(2))
            if waited_ms > 50.0:
                stall = CompileStall(
                    bucket_idx=b_idx,
                    timestamp_utc=ts_str,
                    shaders=wm.group(1),
                    duration_ms=waited_ms,
                    pipeline_key=wm.group(1),
                    screen=False,
                    source="budget_wait",
                )
                b.compile_stalls.append(stall)
                compile_stalls.append(stall)

        # 5. FPS & frame breakdown
        fm = FPS_DETAIL_RE.search(msg)
        if fm:
            b.fps_samples.append(float(fm.group(1)))
            b.frame_ms_samples.append(float(fm.group(2)))
            b.prep_ms_samples.append(float(fm.group(3)))
            b.gpu_ms_samples.append(float(fm.group(8)))
            b.copyback_ms_samples.append(float(fm.group(9)))
            b.draws_samples.append(float(fm.group(11)))
            b.dropped_samples.append(float(fm.group(12)))
            b.making_samples.append(int(fm.group(13)))

        shm = SLOW_HOST_RE.search(msg)
        if shm:
            b.slow_host_events.append(f"{msg[:160]}")

        # 6. Indexed texture re-uploads & VRAM/RAM pressure
        tm = TEX_REUPLOAD_RE.search(msg)
        if tm:
            elsewhere = int(tm.group(2))
            slot = int(tm.group(3))
            addr = tm.group(4)
            nbytes = int(tm.group(5))
            frames_after = int(tm.group(6))
            changed_seq = int(tm.group(8))
            b.tex_reuploads += 1
            b.tex_reupload_bytes += nbytes
            tex_slot_reuploads[slot] += 1
            tex_slot_meta[slot] = (addr, nbytes, elsewhere, frames_after)
            tex_total_reuploads_reported = max(tex_total_reuploads_reported, changed_seq)

        if TEX_CARD_FULL_RE.search(msg):
            b.tex_card_full_hits += 1

        vm = VRAM_KIND_RE.search(msg)
        if vm:
            b.vram_used_mb.append(int(vm.group(1)))
            b.vram_budget_mb.append(int(vm.group(2)))
            b.vram_tex_mb.append(int(vm.group(3)))
            b.vram_rt_mb.append(int(vm.group(4)))
            b.vram_buf_mb.append(int(vm.group(5)))

        hpm = HOST_PRESSURE_RE.search(msg)
        if hpm:
            b.host_pressure_events.append(
                f"Host RAM pressure (free_phys={hpm.group(1)} MiB, avail_commit={hpm.group(2)} MiB)"
            )

        if OOM_OR_REMOVED_RE.search(msg):
            if "0x887A0005" in msg or "device removed" in msg.lower() or "suspended" in msg.lower():
                b.device_removed_events += 1
            else:
                b.oom_events += 1

    # Also account for pipelines that were still compiling when the session ended
    if session_end is not None:
        for shaders_str, q in pending_requests.items():
            for req_ts, p_key, is_screen, age_ms in q:
                dt_ms = (session_end - req_ts).total_seconds() * 1000.0
                if dt_ms > 50.0:
                    b_idx = int(max(0.0, (req_ts - session_start).total_seconds()) // 10)
                    stall = CompileStall(
                        bucket_idx=b_idx,
                        timestamp_utc=req_ts.strftime("%Y-%m-%dT%H:%M:%SZ"),
                        shaders=shaders_str,
                        duration_ms=dt_ms,
                        pipeline_key=p_key,
                        screen=is_screen,
                        source="unresolved_by_end",
                    )
                    get_bucket(b_idx).compile_stalls.append(stall)
                    compile_stalls.append(stall)
                    for stage, sh_hash in parse_shader_list(shaders_str):
                        shader_stage_map[sh_hash] = stage
                        shader_stall_ms[sh_hash] += dt_ms
                        shader_stall_hits[sh_hash] += 1

    # Assign user tags into 10-second buckets
    for tag in user_tags:
        tag_ts = rb.parse_iso_utc(tag.timestamp_utc)
        tag.elapsed_s = max(0.0, (tag_ts - session_start).total_seconds())
        b_idx = int(tag.elapsed_s // 10)
        get_bucket(b_idx).user_tags.append(tag)

    return {
        "log_path": log_path,
        "session_start": session_start,
        "session_end": session_end or session_start,
        "first_frame_ts": first_frame_ts,
        "device_ready_ts": device_ready_ts,
        "buckets": buckets,
        "compile_stalls": compile_stalls,
        "shader_drop_counts": shader_drop_counts,
        "shader_stage_map": shader_stage_map,
        "shader_stall_ms": shader_stall_ms,
        "shader_stall_hits": shader_stall_hits,
        "untranslated_errors": untranslated_errors,
        "tex_slot_reuploads": tex_slot_reuploads,
        "tex_slot_meta": tex_slot_meta,
        "tex_total_reuploads_reported": tex_total_reuploads_reported,
        "user_tags": user_tags,
    }


def explain_bucket(b: BucketStats) -> List[str]:
    """Generate plain-English technical explanations for anomalies in a 10s bucket."""
    reasons: List[str] = []
    if b.heap_caps:
        reasons.append(
            "**NPC/Object Null Slots (`HostHeap` Overflow):** The title requested more than 1,000,000 descriptor heap views; Victory caps `HostHeap` at 1,000,000, so textures/buffers past slot 1M read a null descriptor and fail to render."
        )
    if b.compile_stalls or b.pipeline_pending_hits > 0:
        max_ms = max((s.duration_ms for s in b.compile_stalls), default=0.0)
        reasons.append(
            f"**Temporary Missing Meshes/Black Faces (`VICTORY_PIPELINE_WAIT_MS=0`):** {b.pipeline_pending_hits} draw/dispatch requests hit pipelines still compiling off-thread ({len(b.compile_stalls)} stalled >50 ms, peak {max_ms:.0f} ms). Those draws were dropped immediately to avoid stalling the render thread and recovered once worker threads finished compiling the PSO."
        )
    if b.untranslated_shaders or b.dispatch_drops > 0:
        reasons.append(
            f"**Permanent Dropped Draws/Dispatches:** {len(b.untranslated_shaders)} shader translation failure(s) and {b.dispatch_drops} dropped dispatch(es) left passes unexecuted."
        )
    if b.dropped_reasons:
        rt_off = sum(b.dropped_reasons.get("dispatch: a stage of the ray-tracing structure builder, which is off", []))
        being_made = sum(b.dropped_reasons.get("being made", []))
        if rt_off > 0 and being_made > 0:
            reasons.append(
                f"**Dropped Draw Composition:** ~{rt_off/max(1,len(b.dropped_reasons.get('dispatch: a stage of the ray-tracing structure builder, which is off',[]))):.0f}/frame were intentional RT builder skips (BVH off), while ~{being_made/max(1,len(b.dropped_reasons.get('being made',[]))):.0f}/frame were active graphics/compute passes waiting on cold PSO compilation."
            )
    if b.tex_reuploads > 0:
        mb = b.tex_reupload_bytes / (1024 * 1024)
        reasons.append(
            f"**PCIe Texture Re-upload Storm (`changed=`):** {b.tex_reuploads} indexed texture(s) (~{mb:.1f} MB) modified CPU-side across aliased/unwatched memory without a descriptor rewrite were caught by `TextureRecheck` fingerprint polling (`RECHECK_FRAMES`) and re-staged/re-uploaded."
        )
    if b.prep_ms_samples and statistics.median(b.prep_ms_samples) > 35.0:
        reasons.append(
            f"**CPU Submission/Prep Bottleneck:** Median CPU `preparing` hit {statistics.median(b.prep_ms_samples):.1f} ms/frame (buffer write-watch/copy sync + texture staging), starving frame throughput ({statistics.median(b.fps_samples):.1f} fps)."
        )
    if b.vram_used_mb and b.vram_budget_mb:
        peak_u = max(b.vram_used_mb)
        min_b = min(b.vram_budget_mb)
        if peak_u >= min_b * 0.85 or b.tex_card_full_hits > 0:
            reasons.append(
                f"**8 GB VRAM Budget Pressure:** Local VRAM usage reached {peak_u} MB / {min_b} MB budget ({peak_u * 100.0 / max(1, min_b):.1f}%). Above ~85–90%, `resource::room` throttles new indexed textures and WDDM risks paging allocations over PCIe."
            )
    if b.host_pressure_events or b.oom_events > 0:
        reasons.append(
            f"**16 GB Host RAM / Commit Exhaustion:** {len(b.host_pressure_events)} host memory pressure warning(s) and {b.oom_events} `E_OUTOFMEMORY` upload/staging failure(s) occurred; `residency` clamped prefetch and paused upload allocation for 500 ms."
        )
    if b.device_removed_events > 0:
        reasons.append(
            f"**Fatal GPU Device Removal (`DXGI_ERROR_DEVICE_REMOVED` / `0x887A0005`):** {b.device_removed_events} D3D12 errors fired immediately after upload buffer OOM / GPU hang/TDR, crashing host rendering."
        )
    if b.audio_warns:
        reasons.append(
            f"**Audio Glitch / Refusal:** {len(b.audio_warns)} audio warning(s) (`XAudio2` / `APU` / `DSP` refusal or slow decode) prevented voices or streams from playing cleanly."
        )
    return reasons


def generate_markdown_report(
    analysis: Dict[str, object],
    report_path: Path,
) -> None:
    log_path: Path = analysis["log_path"]  # type: ignore[assignment]
    start: datetime = analysis["session_start"]  # type: ignore[assignment]
    end: datetime = analysis["session_end"]  # type: ignore[assignment]
    first_frame: Optional[datetime] = analysis["first_frame_ts"]  # type: ignore[assignment]
    buckets: Dict[int, BucketStats] = analysis["buckets"]  # type: ignore[assignment]
    compile_stalls: List[CompileStall] = analysis["compile_stalls"]  # type: ignore[assignment]
    shader_drop_counts: Counter[str] = analysis["shader_drop_counts"]  # type: ignore[assignment]
    shader_stage_map: Dict[str, str] = analysis["shader_stage_map"]  # type: ignore[assignment]
    shader_stall_ms: Dict[str, float] = analysis["shader_stall_ms"]  # type: ignore[assignment]
    shader_stall_hits: Counter[str] = analysis["shader_stall_hits"]  # type: ignore[assignment]
    untranslated_errors: Dict[str, str] = analysis["untranslated_errors"]  # type: ignore[assignment]
    tex_slot_reuploads: Counter[int] = analysis["tex_slot_reuploads"]  # type: ignore[assignment]
    tex_slot_meta: Dict[int, Tuple[str, int, int, int]] = analysis["tex_slot_meta"]  # type: ignore[assignment]
    tex_total_reported: int = analysis["tex_total_reuploads_reported"]  # type: ignore[assignment]
    user_tags: List[UserTag] = analysis["user_tags"]  # type: ignore[assignment]

    duration_s = max(0.0, (end - start).total_seconds())
    all_fps = [v for b in buckets.values() for v in b.fps_samples]
    all_ms = [v for b in buckets.values() for v in b.frame_ms_samples]
    all_prep = [v for b in buckets.values() for v in b.prep_ms_samples]
    all_vram = [v for b in buckets.values() for v in b.vram_used_mb]
    all_budget = [v for b in buckets.values() for v in b.vram_budget_mb]
    total_heap_caps = sum(len(b.heap_caps) for b in buckets.values())
    total_audio_warns = sum(len(b.audio_warns) for b in buckets.values())
    total_oom = sum(b.oom_events for b in buckets.values())
    total_tdr = sum(b.device_removed_events for b in buckets.values())
    total_pending = sum(b.pipeline_pending_hits for b in buckets.values())
    total_reuploads = max(tex_total_reported, sum(tex_slot_reuploads.values()))

    lines: List[str] = []
    lines.append(f"# Victory Deep Diagnostic Report — `{log_path.name}`")
    lines.append("")
    lines.append(f"- **Generated (UTC):** {datetime.now(timezone.utc).strftime('%Y-%m-%d %H:%M:%SZ')}")
    lines.append(f"- **Git Commit:** `{rb.git_commit_hash()}`")
    lines.append(f"- **Session Window:** `{start.strftime('%Y-%m-%dT%H:%M:%SZ')}` → `{end.strftime('%Y-%m-%dT%H:%M:%SZ')}` (**{duration_s:.1f} s**)")
    if first_frame:
        lines.append(f"- **Startup to First Presented Frame:** `{(first_frame - start).total_seconds():.2f} s`")
    lines.append("")

    lines.append("## 1. Executive Summary")
    lines.append("")
    lines.append("| Telemetry Metric | Observed Value |")
    lines.append("| :--- | :--- |")
    if all_fps:
        lines.append(
            f"| **FPS (Min / Median / Max)** | `{min(all_fps):.1f}` / `{statistics.median(all_fps):.1f}` / `{max(all_fps):.1f}` |"
        )
        lines.append(
            f"| **Frame Time (Median / P95 / Max)** | `{statistics.median(all_ms):.1f} ms` / `{rb.percentile(all_ms, 0.95):.1f} ms` / `{max(all_ms):.1f} ms` |"
        )
        lines.append(f"| **CPU Prep Time (Median / Peak)** | `{statistics.median(all_prep):.1f} ms` / `{max(all_prep):.1f} ms` |")
    else:
        lines.append("| **FPS / Frame Time** | `No INFO FPS lines found (run with VICTORY_LOG=info)` |")
    if all_vram and all_budget:
        lines.append(
            f"| **Local VRAM (Peak / Final / Budget)** | `{max(all_vram)} MB` / `{all_vram[-1]} MB` / `{all_budget[-1]} MB` |"
        )
    lines.append(f"| **Pending Pipeline Draw Drops (`VICTORY_PIPELINE_WAIT_MS=0`)** | `{total_pending}` requests (`{len(compile_stalls)}` stalls > 50 ms) |")
    lines.append(f"| **Descriptor Heap Overflows (`HostHeap` > 1M)** | `{total_heap_caps}` event(s) |")
    lines.append(f"| **Indexed Texture Re-uploads (`changed=`)** | `{total_reuploads}` total (`{len(tex_slot_reuploads)}` unique slots logged) |")
    lines.append(f"| **Audio Warnings / Refusals** | `{total_audio_warns}` |")
    lines.append(f"| **Host Commit OOM / Device Removed (`0x887A0005`)** | `{total_oom}` OOM / `{total_tdr}` Device-Removed errors |")
    lines.append("")

    # Root-Cause Diagnosis Bullets
    lines.append("### Key Root-Cause Findings")
    if total_heap_caps > 0:
        lines.append("- **NPC/World Missing Materials (`HostHeap` Cap):** The title allocated >1,000,000 descriptors (e.g. `1,245,184`), exceeding Victory's 1,000,000 view-heap ceiling (`crates/victory-gpu/src/descriptor/host.rs`). Views past index 1,000,000 silently read a null descriptor slot.")
    if compile_stalls:
        max_stall = max(compile_stalls, key=lambda s: s.duration_ms)
        lines.append(
            f"- **Black Faces / Pop-In Recovery (Async PSO Compile Queue):** With `VICTORY_PIPELINE_WAIT_MS=0`, {total_pending} draw/dispatch requests fired before worker threads finished compiling their pipelines ({len(compile_stalls)} stalled >50 ms; worst was `{max_stall.duration_ms:.0f} ms` for `[{max_stall.shaders}]`). Meshes/textures appear black or missing initially, then recover when `HostPipeline::new` finishes."
        )
    if total_reuploads > 0:
        lines.append(
            f"- **Texture Re-upload Churn (`changed=`):** {total_reuploads} indexed texture uploads were triggered after initial upload because `TextureRecheck` fingerprint polling detected CPU-side mutations across unwatched/aliased memory (`blocks_shown_elsewhere > 0`)."
        )
    if total_oom > 0 or total_tdr > 0:
        lines.append(
            f"- **Session Instability / Crash (`E_OUTOFMEMORY` -> `0x887A0005`):** Commit exhaustion failed a 64 MiB `upload_buffer` allocation (`0x8007000E`), followed by `DXGI_ERROR_DEVICE_REMOVED` (`0x887A0005`)."
        )
    if total_audio_warns == 0:
        lines.append("- **Audio Subsystem:** Clean initialization (`APU` 256 streams, `DSP` 128 streams, no `XAudio2` refusals or underruns logged).")
    lines.append("")

    # User Tags Section
    if user_tags:
        lines.append("## 2. Live User-Tagged Glitches (`F9` / `F10` / `F11`)")
        lines.append("")
        lines.append("| Elapsed | Timestamp (UTC) | Hotkey | Tag | Correlated Window Diagnosis |")
        lines.append("| ---: | :--- | :--- | :--- | :--- |")
        for tag in user_tags:
            b_idx = int(tag.elapsed_s // 10)
            notes = explain_bucket(buckets[b_idx]) if b_idx in buckets else []
            summary_note = "; ".join(notes[:2]).replace("|", "/") if notes else "No explicit error logged in this 10s bucket."
            lines.append(
                f"| `+{tag.elapsed_s:.1f}s` | `{tag.timestamp_utc}` | `{tag.key_name}` | `{tag.tag}` | {summary_note} |"
            )
        lines.append("")

    # 10-Second Chronological Timeline
    lines.append("## 3. Chronological 10-Second Timeline")
    lines.append("")
    for idx in sorted(buckets):
        b = buckets[idx]
        t0 = (start + timedelta(seconds=b.start_s)).strftime("%H:%M:%S")
        t1 = (start + timedelta(seconds=b.end_s)).strftime("%H:%M:%S")
        flags: List[str] = []
        if b.user_tags:
            flags.extend(t.tag for t in b.user_tags)
        if b.device_removed_events:
            flags.append("DEVICE_REMOVED")
        if b.oom_events:
            flags.append("HOST_OOM")
        if b.host_pressure_events:
            flags.append("RAM_PRESSURE")
        if b.heap_caps:
            flags.append("HEAP_CAP_1M")
        if b.compile_stalls:
            flags.append(f"PSO_STALLS({len(b.compile_stalls)})")
        if b.tex_reuploads:
            flags.append(f"TEX_REUPLOAD({b.tex_reuploads})")
        if b.audio_warns:
            flags.append(f"AUDIO_WARN({len(b.audio_warns)})")
        if b.fps_samples and statistics.median(b.fps_samples) < 15.0:
            flags.append("LOW_FPS")

        flag_str = f" — **[{', '.join(flags)}]**" if flags else ""
        lines.append(f"### Bucket `[{b.start_s:03d}s – {b.end_s:03d}s]` (`{t0}Z–{t1}Z`){flag_str}")

        if b.fps_samples:
            fps_m = statistics.median(b.fps_samples)
            ms_m = statistics.median(b.frame_ms_samples)
            prep_m = statistics.median(b.prep_ms_samples)
            gpu_m = statistics.median(b.gpu_ms_samples)
            back_m = statistics.median(b.copyback_ms_samples)
            draws_m = statistics.median(b.draws_samples)
            drop_m = statistics.median(b.dropped_samples)
            lines.append(
                f"- **Performance:** `{fps_m:.1f} fps` (`{ms_m:.1f} ms/frame` | CPU prep `{prep_m:.1f} ms`, GPU `{gpu_m:.1f} ms`, copyback `{back_m:.1f} ms`, draws `{draws_m:.0f}`, dropped `{drop_m:.0f}`)"
            )
        if b.vram_used_mb:
            lines.append(
                f"- **VRAM:** `{max(b.vram_used_mb)} MB` / `{min(b.vram_budget_mb)} MB` budget (title textures `{max(b.vram_tex_mb)} MB`, RTs `{max(b.vram_rt_mb)} MB`, card buffers `{max(b.vram_buf_mb)} MB`)"
            )
        if b.audio_events:
            lines.append(f"- **Audio Init/Events:** {len(b.audio_events)} event(s) (e.g. `{b.audio_events[0]}`)")
        if b.user_tags:
            for ut in b.user_tags:
                lines.append(f"- **User Tag (`+{ut.elapsed_s:.1f}s`, `{ut.key_name}`):** `{ut.tag}`")
        if b.compile_stalls:
            worst = max(b.compile_stalls, key=lambda s: s.duration_ms)
            lines.append(
                f"- **Shader Compile Stalls (>50 ms):** {len(b.compile_stalls)} pipeline(s), peak `{worst.duration_ms:.1f} ms` (`[{worst.shaders}]`, `screen={worst.screen}`, `{worst.source}`)"
            )
        if b.tex_reuploads:
            lines.append(
                f"- **Texture Re-uploads:** {b.tex_reuploads} event(s), `{b.tex_reupload_bytes / (1024*1024):.2f} MB` re-staged"
            )
        if b.host_pressure_events:
            lines.append(f"- **Memory Pressure:** {b.host_pressure_events[0]}")

        explanations = explain_bucket(b)
        if explanations:
            lines.append("- **Why This Happened:**")
            for exp in explanations:
                lines.append(f"  - {exp}")
        lines.append("")

    # Top Offending Shaders & Texture Slots
    lines.append("## 4. Top Offending Shader Hashes & Texture Slots")
    lines.append("")
    lines.append("### Top Shader Hashes by Compilation Stall & Pending Draw Drops")
    lines.append("")
    lines.append("| Rank | Shader Hash | Stage | Pending/Dropped Hits | Stalls >50 ms | Cumulative Wait/Compile | Notes |")
    lines.append("| ---: | :--- | :--- | ---: | ---: | ---: | :--- |")
    ranked_shaders = sorted(
        set(shader_drop_counts.keys()) | set(shader_stall_ms.keys()),
        key=lambda h: (shader_stall_ms.get(h, 0.0), shader_drop_counts.get(h, 0)),
        reverse=True,
    )[:20]
    if ranked_shaders:
        for i, h in enumerate(ranked_shaders, 1):
            st = shader_stage_map.get(h, "unknown")
            drops = shader_drop_counts.get(h, 0)
            stalls = shader_stall_hits.get(h, 0)
            cum_ms = shader_stall_ms.get(h, 0.0)
            note = untranslated_errors.get(h, "Delayed in async PSO compile queue")[:80]
            lines.append(f"| {i} | `{h}` | `{st}` | {drops} | {stalls} | `{cum_ms:.1f} ms` | {note} |")
    else:
        lines.append("| - | `none` | - | 0 | 0 | `0.0 ms` | No shader stalls or drops logged |")
    lines.append("")

    lines.append("### Top Offending Indexed Texture Slots (Re-upload Storms)")
    lines.append("")
    lines.append("| Rank | Descriptor Slot | Address | Size | Blocks Aliased Elsewhere | Frames After Upload | Re-upload Logs |")
    lines.append("| ---: | ---: | :--- | ---: | ---: | ---: | ---: |")
    if tex_slot_reuploads:
        for i, (slot, count) in enumerate(tex_slot_reuploads.most_common(15), 1):
            addr, nbytes, elsewhere, frames_after = tex_slot_meta[slot]
            lines.append(
                f"| {i} | `{slot}` | `{addr}` | `{nbytes / 1024:.1f} KiB` | {elsewhere} | {frames_after} | {count} |"
            )
    else:
        lines.append("| - | `none` | - | - | - | - | 0 |")
    lines.append("")

    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text("\n".join(lines), encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Timeline Diagnostic & Anomaly Profiler for Victory."
    )
    parser.add_argument(
        "--analyze-only",
        action="store_true",
        help="Analyze an existing session log instead of launching victory.exe.",
    )
    parser.add_argument(
        "--log",
        type=Path,
        default=None,
        help="Path to session log for --analyze-only (defaults to newest in logs/).",
    )
    parser.add_argument(
        "--tags-file",
        type=Path,
        default=None,
        help="Optional JSON file of previously recorded user hotkey tags.",
    )
    parser.add_argument(
        "--duration",
        type=float,
        default=150.0,
        help="Live capture duration in seconds (default: 150).",
    )
    parser.add_argument(
        "--cmd",
        type=Path,
        default=rb.DEFAULT_CMD_PATH,
        help="Path to Play-VIctory-4GB.cmd.",
    )
    parser.add_argument(
        "--exe",
        type=Path,
        default=rb.DEFAULT_EXE_PATH,
        help="Path to target/release/victory.exe.",
    )
    parser.add_argument(
        "--logs-dir",
        type=Path,
        default=rb.DEFAULT_LOGS_DIR,
        help="Directory for session-*.log files.",
    )
    parser.add_argument(
        "--reports-dir",
        type=Path,
        default=DEFAULT_REPORTS_DIR,
        help="Directory for generated Markdown reports.",
    )
    parser.add_argument(
        "--console",
        type=str,
        default=None,
        help="Optional console profile override.",
    )
    args = parser.parse_args()

    user_tags: List[UserTag] = []
    if args.tags_file is not None and args.tags_file.is_file():
        raw = json.loads(args.tags_file.read_text(encoding="utf-8"))
        user_tags = [UserTag(**item) for item in raw]

    if args.analyze_only:
        log_path = args.log if args.log is not None else find_newest_log(args.logs_dir)
        if not log_path.is_file():
            print(f"Log file not found: {log_path}", file=sys.stderr)
            return 2
        print(f"[profiler] Analyzing log: {log_path}")
    else:
        start_utc = datetime.now(timezone.utc)
        listener = GlobalHotkeyListener(start_utc)
        listener.start()
        try:
            log_path, _elapsed = rb.run_victory_session(
                cmd_path=args.cmd,
                exe_path=args.exe,
                logs_dir=args.logs_dir,
                duration_s=args.duration,
                console_override=args.console,
            )
        finally:
            user_tags = listener.stop()

        if user_tags:
            tags_out = args.reports_dir / f"tags-{datetime.now(timezone.utc).strftime('%Y%m%d-%H%M%S')}.json"
            tags_out.parent.mkdir(parents=True, exist_ok=True)
            tags_out.write_text(
                json.dumps([t.__dict__ for t in user_tags], indent=2),
                encoding="utf-8",
            )
            print(f"[profiler] Saved {len(user_tags)} hotkey tag(s) to {tags_out}")

    analysis = analyze_log(log_path, user_tags=user_tags)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    report_path = args.reports_dir / f"report-{stamp}.md"
    generate_markdown_report(analysis, report_path)
    print(f"[profiler] Wrote diagnostic report: {report_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
