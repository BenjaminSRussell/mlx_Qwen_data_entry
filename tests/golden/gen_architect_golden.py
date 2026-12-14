#!/usr/bin/env python3
"""Regenerate ``architect_expected.json`` from the ORIGINAL ``src/qwen_dba/architect/architect.py`` (unchanged).
``tests/architect_parity.rs`` replays it against ``src/architect.rs``.

    PYTHONUTF8=1 python tests/golden/gen_architect_golden.py   # needs pydantic only (no MLX, no Postgres)

``qwen_dba.architect.model`` (mlx-lm) is replaced by a stub via ``sys.modules``; uuid4 and utcnow are fixed.
Only run this when the Python behaviour is meant to change; otherwise the fixture is the contract.
"""
import json
import os
import sys
import tempfile
import types
import uuid
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PKG = ROOT / "src" / "qwen_dba"


def _pkg(name, path):
    m = types.ModuleType(name)
    m.__path__ = [str(path)]
    sys.modules[name] = m
    return m


_pkg("qwen_dba", PKG)
for sub in ("common", "architect"):
    _pkg(f"qwen_dba.{sub}", PKG / sub)
import logging  # noqa: E402

_log = types.ModuleType("qwen_dba.common.logger")
_log.logger = logging.getLogger("golden")
sys.modules["qwen_dba.common.logger"] = _log
_db = types.ModuleType("qwen_dba.common.database")
_db.get_primary_db = _db.get_metrics_db = lambda: None
sys.modules["qwen_dba.common.database"] = _db
_cfg = types.ModuleType("qwen_dba.common.config")
_cfg.get_config = lambda: None
sys.modules["qwen_dba.common.config"] = _cfg
_model = types.ModuleType("qwen_dba.architect.model")


class QwenModel:  # never instantiated: QwenArchitect.__init__ is bypassed
    pass


_model.QwenModel = QwenModel
sys.modules["qwen_dba.architect.model"] = _model

from qwen_dba.common.models import WorkloadSnapshot  # noqa: E402
from qwen_dba.architect import architect as arch_mod, prompt_builder  # noqa: E402
from qwen_dba.architect.prompt_builder import PromptBuilder  # noqa: E402

FIXED = datetime(2026, 3, 4, 5, 6, 7, 890123)
FIXED_ID = "00000000-0000-4000-8000-000000000042"
MODEL_NAME = "Qwen/Qwen2.5-7B-Instruct"
QUANT = "4bit"
FOCUS = ["index", "latency"]


class _FixedDatetime(datetime):
    @classmethod
    def utcnow(cls):
        return FIXED


arch_mod.datetime = _FixedDatetime
prompt_builder.datetime = _FixedDatetime
arch_mod.uuid.uuid4 = lambda: uuid.UUID(FIXED_ID)


class FakeModel:
    def __init__(self):
        self.model_name = MODEL_NAME
        self.response = ""
        self.prompts = []

    def generate(self, prompt):
        self.prompts.append(prompt)
        return self.response


def architect(destination=None):
    a = arch_mod.QwenArchitect.__new__(arch_mod.QwenArchitect)
    output = {} if destination is None else {"destination": destination}
    a.config = types.SimpleNamespace(architect=types.SimpleNamespace(
        model=types.SimpleNamespace(name=MODEL_NAME, quantization=QUANT),
        analysis={"focus_areas": FOCUS}, output=output, prompt={}))
    a.db = None
    a.model = FakeModel()
    a.prompt_builder = PromptBuilder()
    return a


FULL = {
    "recommendation_id": "rec-1", "priority": "high", "recommendation_type": "index", "title": "Add index on users(id)",
    "rationale": "Seq scans dominate.", "config_patch": {"work_mem": "64MB", "nested": {"a": [1, 2.5, None, True]}},
    "expected_effects": {"latency_improvement_percent": 35, "cost_reduction_percent": 12.5, "other": "x"},
    "risk_level": "low", "risk_notes": "Takes a lock.", "migration_sql": "CREATE INDEX CONCURRENTLY i ON users(id);",
    "rollback_sql": "DROP INDEX i;", "confidence_score": 0.82,
}


def with_(**kw):
    d = dict(FULL)
    for k, v in kw.items():
        if v is _DROP:
            d.pop(k, None)
        else:
            d[k] = v
    return json.dumps(d)


_DROP = object()


def cases():
    full = json.dumps(FULL)
    c = [
        full,
        json.dumps(FULL, indent=2),
        "Here is my recommendation:\n" + full + "\nLet me know if you need anything else.",
        "```json\n" + json.dumps(FULL, indent=2) + "\n```",
        "Sure! ```\n" + full + "\n``` Hope that helps {sic}",
        "{}",
        "{ }",
        "",
        "no json here",
        "}{",
        "{",
        "}",
        '{"title": "a"} and {"title": "b"}',
        '{"title": "a"}{"title": "b"}',
        '{"title": "a", "config_patch": {"x": {"y": {"z": [{"w": 1}]}}}}',
        '{"title": "brace in string }"}',
        '{"title": "brace in string {"}',
        '{"title": "caf\u00e9 \u2603 \U0001F600", "rationale": "\\u00e9\\ud83d\\ude00"}',
        '{"title": "ctrl \\u0001 escaped"}',
        '{"confidence_score": NaN}',
        '{"confidence_score": Infinity, "expected_effects": {"latency_improvement_percent": -Infinity}}',
        '{"config_patch": {"a": NaN, "b": [Infinity, -Infinity]}}',
        '{"confidence_score": nan}',
        '{"title": "dup", "title": "second", "priority": "low", "priority": "high"}',
        '{"config_patch": {"k": 1, "j": 2, "k": 3}}',
        '{"config_patch": {"big": 123456789012345678901234567890, "neg": -98765432109876543210}}',
        '{"confidence_score": 123456789012345678901234567890}',
        '{"confidence_score": 1' + "0" * 400 + '}',
        '{"config_patch": {"n": 1' + "0" * 4299 + '}}',
        '{"config_patch": {"n": 1' + "0" * 4300 + '}}',
        '{"confidence_score": 1e400}',
        '{"confidence_score": -0, "config_patch": {"z": -0.0, "e": 1E5, "f": 1.5e-7, "g": 0.1}}',
        '{"confidence_score": 01}',
        '{"confidence_score": 1.}',
        '{"confidence_score": .5}',
        '{"confidence_score": +1}',
        '{"confidence_score": -}',
        "{'title': 'single quotes'}",
        '{"title": "trailing comma",}',
        '{"a": [1, 2,]}',
        '{title: "unquoted"}',
        '{"title": "bad escape \\x41"}',
        '{"title": "bad unicode \\u12G4"}',
        '{"title": "raw\ttab"}',
        '{"title": "raw\nnewline"}',
        '{"title": "ok escapes \\" \\\\ \\/ \\b \\f \\n \\r \\t"}',
        '{"title": true, "flag": false, "nothing": null}',
        '{"title": TRUE}',
        '{ "title" : "spaces" ,\n\t"priority"\r:\n"low" }',
        '{"title": "unterminated}',
        '{"a": 1} // comment }',
        # missing fields / wrong types
        '{"title": "only title"}',
        with_(recommendation_id=_DROP),
        with_(recommendation_id=None),
        with_(recommendation_id=42),
        with_(priority=None),
        with_(priority=3),
        with_(title=None),
        with_(title=["a"]),
        with_(rationale=False),
        with_(config_patch=[]),
        with_(config_patch="work_mem=64MB"),
        with_(config_patch=None),
        with_(expected_effects=_DROP),
        with_(expected_effects=None),
        with_(expected_effects=[]),
        with_(expected_effects="faster"),
        with_(expected_effects=5),
        with_(expected_effects={}),
        with_(expected_effects={"latency_improvement_percent": "12.5", "cost_reduction_percent": "abc"}),
        with_(expected_effects={"latency_improvement_percent": True, "cost_reduction_percent": None}),
        with_(expected_effects={"latency_improvement_percent": [1]}),
        with_(expected_effects={"latency_improvement_percent": " 7 ", "cost_reduction_percent": "1e3"}),
        with_(expected_effects={"latency_improvement_percent": "nan", "cost_reduction_percent": "-inf"}),
        with_(expected_effects={"latency_improvement_percent": "1_000"}),
        with_(confidence_score="0.9"),
        with_(confidence_score=1),
        with_(confidence_score=False),
        with_(confidence_score={"v": 1}),
        with_(risk_notes=5),
        with_(migration_sql=None, rollback_sql=None),
        with_(migration_sql=["CREATE INDEX"]),
        with_(recommendation_type=["index"]),
        with_(recommendation_type={"t": "index"}),
        with_(risk_level=["low"]),
        with_(recommendation_type=["index"], expected_effects=None),
        with_(expected_effects=None, title=None),
        with_(recommendation_type=1),
        with_(recommendation_type=None),
        with_(risk_level=2.5),
        with_(risk_level=None),
        with_(recommendation_type="INDEX"),
        with_(recommendation_type="vector-params"),
        with_(risk_level="critical"),
        with_(risk_level="LOW"),
    ]
    c += [with_(recommendation_type=t) for t in ("index", "query_rewrite", "schema_change", "config_tuning",
                                                  "vector_params", "unknown_type")]
    c += [with_(risk_level=r) for r in ("low", "medium", "high", "extreme")]
    c += [with_(recommendation_type=_DROP, risk_level=_DROP, priority=_DROP, title=_DROP, rationale=_DROP,
                config_patch=_DROP, confidence_score=_DROP, risk_notes=_DROP)]
    return c


def outcome(fn):
    try:
        return {"ok": fn()}
    except Exception as e:  # noqa: BLE001 - the class is what we record
        return {"exc": type(e).__name__}


def read_file(path):
    with open(path, newline="") as f:  # raw: on Windows the text-mode write produced CRLF
        return f.read().replace("\r\n", "\n")


def main():
    snap = WorkloadSnapshot(
        snapshot_timestamp=datetime(2026, 3, 1, 12, 0), window_start=datetime(2026, 3, 1, 11, 0),
        window_end=datetime(2026, 3, 1, 12, 0), query_fingerprint="select * from users where id = ?",
        query_type="SELECT", query_source="postgres", example_query="SELECT * FROM users WHERE id = 1", execution_count=120,
        total_execution_time_ms=2400.0, avg_execution_time_ms=20.0, p95_latency_ms=55.5, p99_latency_ms=80.0,
        max_latency_ms=120.0, min_latency_ms=1.5, error_count=1, error_rate=1 / 120, impact_score=2400.0)
    tmp = Path(tempfile.mkdtemp())
    cwd = os.getcwd()
    os.chdir(tmp)
    try:
        out_cases = []
        prompt = None
        for i, resp in enumerate(cases()):
            a = architect("file")
            rec = {"response": resp}
            parsed = outcome(lambda: a._parse_response(resp))
            rec["parse"] = parsed if "exc" in parsed else {"ok": None if parsed["ok"] is None else json.dumps(parsed["ok"])}
            if parsed.get("ok") is not None:
                def create():
                    r = a._create_recommendation(parsed["ok"])
                    a._output_recommendation(r)
                    p = Path("recommendations") / f"recommendation_{r.recommendation_id}.json"
                    text = read_file(p)
                    p.unlink()
                    return text
                rec["create"] = outcome(create)
            a.model.response = resp
            g = a.generate_recommendation(workload_snapshots=[snap], eval_results=[])
            rec["generate"] = None if g is None else json.dumps(g.dict(), indent=2, default=str)
            prompt = a.model.prompts[0]
            out_cases.append(rec)

        a = architect("file")
        base = a._create_recommendation(dict(FULL))
        dests = {}
        for d in (None, "database", "file", "slack", "stdout", "nonsense"):
            a = architect(d)
            a._output_recommendation(base)
            files = sorted(p.name for p in Path("recommendations").glob("*")) if Path("recommendations").exists() else []
            for p in Path("recommendations").glob("*"):
                p.unlink()
            dests[str(d)] = files
    finally:
        os.chdir(cwd)

    out = {
        "fixed_now": FIXED.isoformat(), "fixed_id": FIXED_ID, "model_name": MODEL_NAME, "model_version": QUANT,
        "focus_areas": FOCUS, "snapshot": json.loads(snap.model_dump_json()), "prompt": prompt,
        "cases": out_cases, "destinations": dests,
    }
    (HERE / "architect_expected.json").write_bytes(json.dumps(out, indent=1, ensure_ascii=True).encode("utf-8"))
    print(f"{len(out_cases)} cases")


if __name__ == "__main__":
    main()
