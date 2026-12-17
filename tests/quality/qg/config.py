"""Threshold loading: tests/quality/thresholds.toml (TOML, Python >= 3.11)."""
from __future__ import annotations

import os
import tomllib
from types import SimpleNamespace

DEFAULT = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "thresholds.toml")


def load(path=None, overrides=None):
    """Load DEFAULT, then overlay `path` (section-wise) and `overrides` ({"sec.key": value})."""
    with open(DEFAULT, "rb") as f:
        raw = tomllib.load(f)
    if path and os.path.abspath(path) != os.path.abspath(DEFAULT):
        with open(path, "rb") as f:
            for sec, vals in tomllib.load(f).items():
                raw.setdefault(sec, {}).update(vals)
    path = path or DEFAULT
    if overrides:
        for k, v in overrides.items():  # "section.key" -> value
            sec, key = k.split(".", 1)
            raw.setdefault(sec, {})[key] = v
    ns = {sec: SimpleNamespace(**vals) for sec, vals in raw.items()}
    return SimpleNamespace(path=path, raw=raw, **ns)
