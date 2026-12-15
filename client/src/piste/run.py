"""A run: buffers log calls and ships them to the server from a background thread."""

from __future__ import annotations

import atexit
import collections
import dataclasses
import gzip
import json
import math
import os
import shutil
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Mapping
from typing import Any

from .keyed import Keyed
from .media import Media
from .sysstats import SystemMonitor

DEFAULT_URL = "http://localhost:7879"
FLUSH_INTERVAL = 1.0  # seconds between batches
MAX_BATCH = 5000  # rows per request
HEARTBEAT = 30.0  # seconds of silence before an empty keep-alive batch
_SKIP = object()


def _warn(msg: str) -> None:
    print(f"piste: {msg}", file=sys.stderr)


def _jsonable(config: Any) -> dict:
    """Turn a dict, argparse namespace or dataclass into plain JSON data."""
    if config is None:
        return {}
    if dataclasses.is_dataclass(config) and not isinstance(config, type):
        config = dataclasses.asdict(config)
    elif not isinstance(config, Mapping):
        config = vars(config)
    return json.loads(json.dumps(dict(config), default=str))


def _scalar(v: Any) -> Any:
    """A float, None for NaN/inf, or _SKIP if the value is not a number."""
    if not isinstance(v, (bool, int, float)):
        item = getattr(v, "item", None)  # numpy and torch scalars
        if item is None:
            return _SKIP
        try:
            v = item()
        except (TypeError, ValueError, RuntimeError):  # e.g. a multi-element tensor
            return _SKIP
    try:
        f = float(v)
    except (TypeError, ValueError, OverflowError):
        return _SKIP
    return f if math.isfinite(f) else None


def _flatten(data: Mapping[str, Any], prefix: str = ""):
    for k, v in data.items():
        key = f"{prefix}{k}"
        if isinstance(v, Mapping):
            yield from _flatten(v, key + "/")
        else:
            yield key, v


class Run:
    """One training run. Create it with :func:`piste.init`."""

    def __init__(
        self,
        project: str = "default",
        name: str | None = None,
        config: Any = None,
        *,
        url: str | None = None,
        resume: int | None = None,
        system_interval: float | None = 10.0,
    ):
        self.url = (url or os.environ.get("PISTE_URL") or DEFAULT_URL).rstrip("/")
        body: dict = {"project": project, "name": name, "config": _jsonable(config)}
        if resume is not None:
            body["resume"] = int(resume)
        try:
            info = self._request("POST", "/api/runs", body)
        except urllib.error.HTTPError as e:
            raise RuntimeError(
                f"piste server at {self.url} refused the run: {e.code} {e.read().decode(errors='replace')}"
            ) from e
        except OSError as e:
            raise ConnectionError(
                f"cannot reach the piste server at {self.url} (set PISTE_URL or pass url=): {e}"
            ) from e

        self.id: int = info["id"]
        self.name: str = info["name"]
        self.project: str = info["project"]
        self.config: dict = body["config"]
        self.created_at: float = info["created_at"]
        # Timestamps are sent on the server's clock so that curves of runs
        # from different machines line up.
        self._clock_offset = info["server_time"] - time.time()
        self._step = 0 if info.get("last_step") is None else info["last_step"] + 1

        self._rows: collections.deque = collections.deque()
        self._media: collections.deque = collections.deque()
        self._cv = threading.Condition()
        self._closed = False
        self._deadline = math.inf
        self._exit_state = "finished"
        self._warned: set = set()
        self._tmp = tempfile.mkdtemp(prefix="piste-")

        self._sender = threading.Thread(
            target=self._send_loop, name="piste-sender", daemon=True
        )
        self._sender.start()
        self._monitor = (
            SystemMonitor(self, system_interval) if system_interval else None
        )
        self._prev_excepthook = sys.excepthook
        sys.excepthook = self._on_exception
        atexit.register(self._atexit)
        print(f"piste: run {self.name} -> {self.url}/r/{self.id}", file=sys.stderr)

    # ------------------------------------------------------------ public

    def now(self) -> float:
        """Current time on the server's clock."""
        return time.time() + self._clock_offset

    def log(self, data: Mapping[str, Any], step: int | None = None) -> None:
        """Log numbers, keyed values and media for one step.

        Without ``step``, each call advances the step by one. Nested dicts are
        flattened to ``a/b`` names; the part before the first slash groups
        charts in the UI. Steps of a metric must increase: a point at a step
        the metric has already passed is dropped by the server.
        """
        if self._closed:
            raise RuntimeError("this run is finished")
        step = self._step if step is None else int(step)
        self._step = step + 1
        metrics = {}
        keyed = {}
        for key, value in _flatten(data):
            if isinstance(value, Keyed):
                values = {}
                for k, v in value.values.items():
                    v = _scalar(v)
                    if v is _SKIP:
                        self._warn_once(
                            key, f"skipping non-numeric values of keyed {key!r}"
                        )
                        continue
                    values[str(k)] = v
                if values:
                    keyed[key] = {"v": values}
                    if value.domain:
                        keyed[key]["d"] = list(value.domain)
                continue
            if isinstance(value, Media):
                item = (
                    key,
                    step,
                    value._snapshot(self._tmp),
                    os.path.basename(value.path),
                    value.caption,
                )
                with self._cv:
                    self._media.append(item)
                continue
            v = _scalar(value)
            if v is _SKIP:
                self._warn_once(
                    key,
                    f"skipping {key!r}: {type(value).__name__} is not a number, piste.Keyed or piste media",
                )
                continue
            metrics[key] = v
        if metrics or keyed:
            self._enqueue(step, metrics, keyed)

    def update_config(self, config: Any) -> None:
        """Merge more keys into the run's config."""
        new = _jsonable(config)
        self.config.update(new)
        try:
            self._request("POST", f"/api/runs/{self.id}/config", {"config": new})
        except OSError as e:
            _warn(f"could not update config: {e}")

    def finish(self, state: str = "finished", timeout: float = 120.0) -> None:
        """Send everything still buffered and close the run.

        ``state`` is "finished" or "failed". Gives up after ``timeout`` seconds
        if the server cannot be reached.
        """
        if self._closed:
            return
        if self._monitor:
            self._monitor.stop()
        with self._cv:
            self._closed = True
            self._deadline = time.monotonic() + timeout
            self._cv.notify_all()
        self._sender.join(timeout + 35)
        try:
            self._request("POST", f"/api/runs/{self.id}/finish", {"state": state})
        except OSError as e:
            _warn(f"could not mark run {self.name} as {state}: {e}")
        shutil.rmtree(self._tmp, ignore_errors=True)
        atexit.unregister(self._atexit)
        if sys.excepthook == self._on_exception:
            sys.excepthook = self._prev_excepthook

    def __enter__(self) -> Run:  # noqa: PYI034 - typing.Self needs Python 3.11
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.finish("failed" if exc_type else "finished")

    # ------------------------------------------------------------ internals

    def _enqueue(self, step: int, metrics: dict, keyed: dict | None = None) -> None:
        row = {"step": step, "t": self.now(), "m": metrics}
        if keyed:
            row["k"] = keyed
        with self._cv:
            self._rows.append(row)
            if len(self._rows) >= MAX_BATCH:
                self._cv.notify_all()

    def _warn_once(self, key: str, msg: str) -> None:
        if key not in self._warned:
            self._warned.add(key)
            _warn(msg)

    def _on_exception(self, exc_type, exc, tb) -> None:
        self._exit_state = "failed"
        self._prev_excepthook(exc_type, exc, tb)

    def _atexit(self) -> None:
        self.finish(self._exit_state)

    def _request(
        self,
        method: str,
        path: str,
        body: Any = None,
        compress: bool = False,
        timeout: float = 30.0,
    ) -> Any:
        headers = {"Content-Type": "application/json"}
        data = None if body is None else json.dumps(body, allow_nan=False).encode()
        if data is not None and compress and len(data) > 1024:
            data = gzip.compress(data, compresslevel=1)
            headers["Content-Encoding"] = "gzip"
        req = urllib.request.Request(
            self.url + path, data=data, headers=headers, method=method
        )
        with urllib.request.urlopen(req, timeout=timeout) as res:
            return json.loads(res.read() or b"null")

    def _upload(
        self, key: str, step: int, path: str, filename: str, caption: str | None
    ) -> None:
        q = {"key": key, "step": step, "filename": filename}
        if caption:
            q["caption"] = caption
        url = f"{self.url}/api/runs/{self.id}/media?{urllib.parse.urlencode(q)}"
        with open(path, "rb") as f:
            headers = {
                "Content-Type": "application/octet-stream",
                "Content-Length": str(os.path.getsize(path)),
            }
            req = urllib.request.Request(url, data=f, headers=headers, method="PUT")
            with urllib.request.urlopen(req, timeout=600) as res:
                res.read()

    def _send_loop(self) -> None:
        backoff = 1.0
        last_ok = time.monotonic()
        while True:
            with self._cv:
                if not self._closed and len(self._rows) < MAX_BATCH:
                    self._cv.wait(FLUSH_INTERVAL)
                rows = [
                    self._rows.popleft() for _ in range(min(len(self._rows), MAX_BATCH))
                ]
                media = self._media.popleft() if self._media else None
                closed = self._closed
            if not rows and media is None:
                if closed:
                    return
                if time.monotonic() - last_ok < HEARTBEAT:
                    continue
            try:
                # An empty batch is a heartbeat: it tells the server we are alive.
                res = self._request(
                    "POST", f"/api/runs/{self.id}/log", {"rows": rows}, compress=True
                )
                if res.get("dropped"):
                    self._warn_once(
                        "\0dropped",
                        "the server dropped points whose step did not advance; steps of a metric must increase",
                    )
                rows = []
                if media is not None:
                    self._upload(*media)
                    os.unlink(media[2])
                    media = None
                last_ok = time.monotonic()
                backoff = 1.0
            except urllib.error.HTTPError as e:
                if e.code < 500:
                    # The server understood and said no (e.g. the run was deleted): retrying cannot help.
                    _warn(
                        f"server rejected data ({e.code} {e.read().decode(errors='replace')[:200]}); dropping it"
                    )
                    last_ok = time.monotonic()
                    continue
                if not self._retry(rows, media, e, backoff):
                    return
                backoff = min(backoff * 2, 30.0)
            except OSError as e:
                if not self._retry(rows, media, e, backoff):
                    return
                backoff = min(backoff * 2, 30.0)

    def _retry(self, rows: list, media: Any, err: Exception, backoff: float) -> bool:
        """Put unsent data back and wait. False once a finishing run is out of time."""
        with self._cv:
            self._rows.extendleft(reversed(rows))
            if media is not None:
                self._media.appendleft(media)
            pending = len(self._rows)
            if time.monotonic() > self._deadline:
                _warn(
                    f"giving up: {pending} log rows and {len(self._media)} files were not sent ({err})"
                )
                return False
            self._warn_once(
                "\0offline", f"cannot reach {self.url} ({err}); buffering and retrying"
            )
            self._cv.wait(
                min(backoff, max(0.0, self._deadline - time.monotonic()))
                if self._closed
                else backoff
            )
        return True
