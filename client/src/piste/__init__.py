"""Client for the piste experiment tracking server.

    import piste

    run = piste.init(project="mnist", config={"lr": 3e-4})
    for step in range(1000):
        run.log({"train/loss": loss})
    run.log({"samples": piste.Video("rollout.mp4")})
    run.finish()

The server address comes from ``url=`` or the ``PISTE_URL`` environment
variable (default ``http://localhost:7879``).
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from .keyed import Keyed, Stacked
from .media import Image, Video
from .run import Run

__all__ = [
    "Image",
    "Keyed",
    "Run",
    "Stacked",
    "Video",
    "finish",
    "init",
    "log",
    "run",
]
__version__ = "0.1.0"

#: The run started by the most recent :func:`init`, if it is still open.
run: Run | None = None


def init(
    project: str = "default",
    name: str | None = None,
    config: Any = None,
    *,
    url: str | None = None,
    resume: int | None = None,
    system_interval: float | None = 10.0,
) -> Run:
    """Start a run (or, with ``resume=<run id>``, continue an existing one).

    ``system_interval`` is the number of seconds between system/GPU samples;
    ``None`` turns them off.
    """
    global run
    if run is not None:
        run.finish()
    run = Run(
        project, name, config, url=url, resume=resume, system_interval=system_interval
    )
    return run


def log(data: Mapping[str, Any], step: int | None = None) -> None:
    """Log to the run started by :func:`init`."""
    if run is None:
        raise RuntimeError("call piste.init() before piste.log()")
    run.log(data, step=step)


def finish(state: str = "finished") -> None:
    """Flush and close the run started by :func:`init`."""
    global run
    if run is not None:
        run.finish(state)
        run = None
