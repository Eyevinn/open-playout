"""Result model + text / JSON / markdown rendering."""
from __future__ import annotations

import json
import time

PASS, FAIL, WARN, SKIP, INFO, NA = "PASS", "FAIL", "WARN", "SKIPPED", "INFO", "N/A"


class Result:
    def __init__(self, rid, section, name, status, detail="", measured=None, threshold=None,
                 tr101290=None, standard=None, engine="python"):
        self.id, self.section, self.name, self.status = rid, section, name, status
        self.detail, self.measured, self.threshold = detail, measured, threshold
        self.tr101290, self.standard, self.engine = tr101290, standard, engine
        self.waived = None

    def to_dict(self):
        d = {"id": self.id, "section": self.section, "name": self.name, "status": self.status,
             "engine": self.engine, "detail": self.detail}
        for k in ("measured", "threshold", "tr101290", "standard"):
            v = getattr(self, k)
            if v is not None:
                d[k] = v
        if self.waived:
            d["waived"] = self.waived
        return d


class Report:
    def __init__(self, input_path, cfg_path):
        self.results: list[Result] = []
        self.input, self.cfg_path = input_path, cfg_path
        self.meta = {}
        self.started = time.time()
        self.waivers = {}

    def add(self, *a, **k):
        r = Result(*a, **k)
        self.results.append(r)
        return r

    def check(self, rid, section, name, ok, detail="", warn_only=False, **k):
        return self.add(rid, section, name, PASS if ok else (WARN if warn_only else FAIL), detail, **k)

    def skip(self, rid, section, name, why, **k):
        return self.add(rid, section, name, SKIP, why, **k)

    def info(self, rid, section, name, detail, **k):
        return self.add(rid, section, name, INFO, detail, **k)

    def na(self, rid, section, name, why, **k):
        return self.add(rid, section, name, NA, why, **k)

    def apply_waivers(self, waivers):
        for r in self.results:
            w = waivers.get(r.id)
            if w and r.status in (FAIL, WARN):
                r.waived = w
                r.status = "WAIVED"

    def counts(self):
        c = {}
        for r in self.results:
            c[r.status] = c.get(r.status, 0) + 1
        return c

    def verdict(self, strict=False):
        c = self.counts()
        if c.get(FAIL):
            return "FAIL"
        if strict and c.get(SKIP):
            return "FAIL"
        if c.get(SKIP):
            return "PASS_DEGRADED"
        return "PASS"

    def exit_code(self, strict=False):
        return 1 if self.verdict(strict) == "FAIL" else 0

    def to_json(self, strict=False):
        return {
            "schema": "open-playout-quality-gate/1",
            "input": self.input,
            "config": self.cfg_path,
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "verdict": self.verdict(strict),
            "strict": strict,
            "counts": self.counts(),
            "meta": self.meta,
            "results": [r.to_dict() for r in self.results],
        }

    def to_text(self, strict=False):
        out = [f"== Quality gate: {self.input}", f"   config: {self.cfg_path}"]
        for k, v in self.meta.items():
            out.append(f"   {k}: {v}")
        sec = None
        for r in self.results:
            if r.section != sec:
                sec = r.section
                out.append("")
                out.append(f"-- {sec}")
            tag = {"SKIPPED": "SKIPPED", "WAIVED": "WAIVED"}.get(r.status, r.status)
            line = f"[{tag:7}] {r.id}: {r.name}"
            if r.tr101290:
                line += f"  <{r.tr101290}>"
            out.append(line)
            if r.detail:
                out.append(f"           {r.detail}")
            if r.waived:
                out.append(f"           waived: {r.waived}")
        c = self.counts()
        out.append("")
        out.append("   summary: " + ", ".join(f"{k}={v}" for k, v in sorted(c.items())))
        v = self.verdict(strict)
        out.append(f"RESULT: {v}" + (" (some checks SKIPPED, see above; use --strict to fail on this)" if v == "PASS_DEGRADED" else ""))
        fails = [r for r in self.results if r.status == FAIL]
        if fails:
            out.append("failed checks:")
            for r in fails:
                out.append(f"  - {r.id}" + (f" <{r.tr101290}>" if r.tr101290 else "") + f": {r.detail}")
        return "\n".join(out)

    def to_markdown(self, strict=False):
        v = self.verdict(strict)
        out = [f"### Quality gate: {v}", "", f"`{self.input}`", "", "| status | check | TR 101 290 | detail |", "|---|---|---|---|"]
        for r in self.results:
            if r.status in (INFO, NA) and not r.tr101290:
                continue
            out.append(f"| {r.status} | `{r.id}` {r.name} | {r.tr101290 or ''} | {r.detail.replace('|', '/')} |")
        return "\n".join(out)

    def dump(self, json_path=None, text_path=None, md_path=None, strict=False):
        if json_path:
            with open(json_path, "w") as f:
                json.dump(self.to_json(strict), f, indent=1)
        if text_path:
            with open(text_path, "w") as f:
                f.write(self.to_text(strict) + "\n")
        if md_path:
            with open(md_path, "w") as f:
                f.write(self.to_markdown(strict) + "\n")
