"""Keyed values for ``run.log``: one number per key, drawn as a heatmap or a stack."""

from __future__ import annotations

import math
import re
from collections.abc import Mapping
from typing import Any

COLOR_NAMES = frozenset({"good", "warning", "critical", "neutral"})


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

    def _options(self) -> dict:
        """How to draw the metric, as the server's log row spells it."""
        return {"d": list(self.domain)} if self.domain else {}


class Stacked(Keyed):
    """One metric's values under several keys at a step, drawn stacked.

        run.log({"eval/outcome": piste.Stacked({"win": 0.5, "draw": 0.3, "loss": 0.2})})

    The UI draws the keys as areas stacked on each other over the steps, the
    first key at the bottom, so it suits parts that add up to a whole.

    ``colors`` maps keys to ``"good"``, ``"warning"``, ``"critical"``,
    ``"neutral"`` or a ``"#rrggbb"`` colour; other keys take the chart palette
    in order. ``domain=(lo, hi)`` fixes the value axis.
    """

    def __init__(
        self,
        values: Mapping[Any, Any],
        colors: Mapping[Any, str] | None = None,
        domain: tuple[float, float] | None = None,
    ):
        super().__init__(values, domain)
        for color in (colors or {}).values():
            if color not in COLOR_NAMES and not re.fullmatch(r"#[0-9a-fA-F]{6}", color):
                raise ValueError(
                    f"a colour is one of {sorted(COLOR_NAMES)} or '#rrggbb', got {color!r}"
                )
        self.colors = {str(key): color for key, color in (colors or {}).items()}

    def _options(self) -> dict:
        order = [str(key) for key in self.values]
        options = {**super()._options(), "s": "stack", "o": order}
        if self.colors:
            options["c"] = [self.colors.get(key, "") for key in order]
        return options
