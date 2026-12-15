"""Keyed values for ``run.log``: one number per key, drawn as a heatmap."""

from __future__ import annotations

import math
from collections.abc import Mapping
from typing import Any


class Keyed:
    """One metric's values under several keys at a step.

        run.log({"eval/win_rate": piste.Keyed({"bot_a": 0.7, "bot_b": 0.4})})

    The UI draws the metric as a heatmap: steps across, keys up, colour for the
    value. Keys are strings or numbers; when every key is a number the rows are
    in numeric order. Keys may come and go between steps.

    ``domain=(lo, hi)`` fixes the colour range, so that a colour means the same
    value throughout a run and across runs. Without it the range follows the
    data on screen.
    """

    def __init__(
        self,
        values: Mapping[Any, Any],
        domain: tuple[float, float] | None = None,
    ):
        for key in values:
            if isinstance(key, bool) or not isinstance(key, (str, int, float)):
                raise TypeError(
                    f"Keyed keys must be strings or numbers, got {type(key).__name__}"
                )
        if domain is not None:
            lo, hi = (float(bound) for bound in domain)
            if not (math.isfinite(lo) and math.isfinite(hi) and lo < hi):
                raise ValueError(f"domain must be (lo, hi) with lo < hi, got {domain!r}")
            domain = (lo, hi)
        self.values = dict(values)
        self.domain = domain
