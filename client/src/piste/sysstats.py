"""Background sampling of GPU, CPU and memory, logged as ``system/...`` metrics.

NVIDIA GPUs are read with ``nvidia-smi`` and Apple-silicon GPUs with ``ioreg``;
both ship with the driver / OS, so GPU stats need no extra Python packages.
CPU and memory use psutil when it is installed.
"""

from __future__ import annotations

import contextlib
import os
import platform
import re
import shutil
import subprocess
import sys
import threading

GIB = 1024.0**3

_NVIDIA_FIELDS = (
    "index,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw"
)


def _run(cmd: list, timeout: float = 5.0) -> str | None:
    try:
        return subprocess.run(
            cmd, capture_output=True, text=True, timeout=timeout, check=True
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return None


def _num(text: str) -> float | None:
    try:
        return float(text)
    except ValueError:  # "[N/A]" on cards that do not report a field
        return None


def parse_nvidia_smi(out: str) -> dict[str, float]:
    """Parse ``nvidia-smi --query-gpu=<_NVIDIA_FIELDS> --format=csv,noheader,nounits``."""
    stats: dict[str, float] = {}
    for line in out.strip().splitlines():
        parts = [p.strip() for p in line.split(",")]
        if len(parts) != 6:
            continue
        idx = parts[0]
        util, used, total, temp, power = (_num(p) for p in parts[1:])
        if util is not None:
            stats[f"system/gpu.{idx}.util_pct"] = util
        if used is not None:
            stats[f"system/gpu.{idx}.mem_gb"] = used / 1024.0  # MiB -> GiB
            if total:
                stats[f"system/gpu.{idx}.mem_pct"] = 100.0 * used / total
        if temp is not None:
            stats[f"system/gpu.{idx}.temp_c"] = temp
        if power is not None:
            stats[f"system/gpu.{idx}.power_w"] = power
    return stats


def parse_ioreg(out: str) -> dict[str, float]:
    """Parse ``ioreg -r -d 1 -w 0 -c IOAccelerator`` (Apple GPUs)."""
    stats: dict[str, float] = {}
    util = re.search(r'"Device Utilization %"\s*=\s*(\d+)', out)
    mem = re.search(r'"In use system memory"\s*=\s*(\d+)', out)
    if util:
        stats["system/gpu.util_pct"] = float(util.group(1))
    if mem:
        stats["system/gpu.mem_gb"] = int(mem.group(1)) / GIB
    return stats


class SystemMonitor:
    def __init__(self, run, interval: float):
        self._run = run
        self._interval = max(1.0, float(interval))
        self._stop = threading.Event()
        self._last_step = -1
        self._nvidia = shutil.which("nvidia-smi")
        self._apple = platform.system() == "Darwin" and shutil.which("ioreg")
        try:
            import psutil

            self._psutil = psutil
            self._proc = psutil.Process()
            psutil.cpu_percent(None)  # first call only sets the baseline
        except ImportError:
            self._psutil = None
        self._thread = threading.Thread(
            target=self._loop, name="piste-system", daemon=True
        )
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()

    def _loop(self) -> None:
        # A first sample soon after start, so short runs get system stats too.
        delay = min(2.0, self._interval)
        while not self._stop.wait(delay):
            delay = self._interval
            try:
                stats = self.sample()
            except Exception:  # noqa: BLE001, S112 - a failed sample must never stop the monitor
                continue
            if not stats or self._stop.is_set():
                continue
            # System series are indexed by whole seconds since the run began,
            # which keeps increasing across a resume.
            step = max(self._last_step + 1, int(self._run.now() - self._run.created_at))
            self._last_step = step
            self._run._enqueue(step, stats)

    def sample(self) -> dict[str, float]:
        stats: dict[str, float] = {}
        if self._nvidia:
            out = _run(
                [
                    self._nvidia,
                    f"--query-gpu={_NVIDIA_FIELDS}",
                    "--format=csv,noheader,nounits",
                ]
            )
            if out:
                stats.update(parse_nvidia_smi(out))
        if self._apple:
            out = _run([self._apple, "-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"])
            if out:
                stats.update(parse_ioreg(out))
            # Memory held by this process on the GPU, if PyTorch is already in use.
            torch = sys.modules.get("torch")
            # Older torch builds lack these calls; then the stat is left out.
            with contextlib.suppress(AttributeError, RuntimeError):
                if torch is not None and torch.backends.mps.is_available():
                    stats["system/gpu.process_mem_gb"] = (
                        torch.mps.driver_allocated_memory() / GIB
                    )
        if self._psutil:
            vm = self._psutil.virtual_memory()
            stats["system/cpu.util_pct"] = self._psutil.cpu_percent(None)
            stats["system/memory.used_pct"] = vm.percent
            stats["system/memory.process_gb"] = self._proc.memory_info().rss / GIB
        else:
            try:
                stats["system/cpu.load_1m"] = os.getloadavg()[0]
            except OSError:
                pass
        return stats
