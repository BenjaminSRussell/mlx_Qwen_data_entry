#!/usr/bin/env python3
"""Data-parity fixtures for the PostgreSQL layer: runs a fixed sequence of operations with the ORIGINAL Python
(SQLAlchemy) code against a real PostgreSQL and dumps every qwen_dba table. ``tests/db.rs`` runs the same
sequence through the Rust code and must produce the same dump.

    QWEN_DBA_TEST_DATABASE_URL=postgresql+psycopg2://qwen:qwen@localhost:5432/qwen_dba_test \
      PYTHONUTF8=1 python tests/golden/gen_golden_db.py      # needs pydantic sqlalchemy psycopg2-binary pglast pyyaml

DESTRUCTIVE: drops and recreates the ``qwen_dba`` schema of that database.
"""
import json
import os
import sys
import types
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PKG = ROOT / "src" / "qwen_dba"
URL = os.environ["QWEN_DBA_TEST_DATABASE_URL"]
os.environ["REVIEW_MODE"] = "1"


def _pkg(name, path):
    m = types.ModuleType(name)
    m.__path__ = [str(path)]
    sys.modules[name] = m


_pkg("qwen_dba", PKG)
for sub in ("common", "profiler", "architect", "eval_harness", "review"):
    _pkg(f"qwen_dba.{sub}", PKG / sub)
sys.modules["qwen_dba.review"].__dict__.update({})

from qwen_dba.common.database import Database  # noqa: E402
from qwen_dba.common.models import EvalResult, Recommendation, WorkloadSnapshot  # noqa: E402
from qwen_dba.eval_harness.harness import EvalHarness  # noqa: E402
from qwen_dba.profiler import pg_stat_statements as pgss  # noqa: E402
from qwen_dba.profiler.profiler import WorkloadProfiler  # noqa: E402
from qwen_dba.architect import store  # noqa: E402
from qwen_dba.review.queue import ReviewError, ReviewQueue  # noqa: E402

exp = json.loads((HERE / "expected.json").read_text(encoding="utf-8"))
db = Database(URL)
db.execute_raw("DROP SCHEMA IF EXISTS qwen_dba CASCADE")
db.execute_script(str(ROOT / "sql" / "001_create_schema.sql"))
db.execute_raw("DROP TABLE IF EXISTS qd_scratch")
db.execute_raw("CREATE TABLE qd_scratch (id int, name text)")

FIXED = datetime(2026, 3, 4, 5, 6, 7, 890123)
log = []

# --- workload snapshots (insert + upsert on the unique key)
snaps = [WorkloadSnapshot.model_validate(s) for s in exp["aggregate"][1]["snapshots"]]
prof = object.__new__(WorkloadProfiler)
prof.db = db
prof._pending_capture = None
log.append(("save_snapshots", prof.save_snapshots(snaps)))
bumped = snaps[0].model_copy(update={"execution_count": 999, "avg_execution_time_ms": 12.345, "p95_latency_ms": 77.7, "impact_score": 5555.5})
log.append(("save_snapshots_upsert", prof.save_snapshots([bumped])))
loaded = store.load_recent_workload_snapshots(db, 3)
log.append(("load_recent", [s.model_dump_json() for s in loaded]))

# --- recommendations
recs = []
for i, c in enumerate(exp["stub"][:3]):
    r = dict(c["recommendation"], recommendation_id=f"rec-{i}")
    recs.append(Recommendation.model_validate(r))
log.append(("save_recommendation", [store.save_recommendation(db, r) for r in recs]))
log.append(("save_recommendation_duplicate", store.save_recommendation(db, recs[0])))

# --- evaluation results
h = object.__new__(EvalHarness)
h.db = db
evals = [
    EvalResult(eval_timestamp=FIXED, eval_type="rag_accuracy", metrics={"mrr": 0.5, "test_count": 3}, rag_mrr=0.5,
               rag_precision_at_k=0.25, rag_recall_at_k=0.75, test_count=3, overall_score=0.5),
    EvalResult(eval_timestamp=FIXED, eval_type="slo_check", metrics={"slo_passed": False}, p95_latency_ms=600.123456,
               p99_latency_ms=1200.5, error_rate=0.0123, slo_passed=False,
               slo_violations={"p95_latency": {"actual": 600.123456, "threshold": 500}}),
    EvalResult(eval_timestamp=FIXED, eval_type="business_metrics", metrics={"score": 0.85}, overall_score=0.85),
]
log.append(("save_eval", [h.save_result(e) for e in evals]))

# --- review queue
q = ReviewQueue(db, target_db_factory=lambda name: db, review_mode=True)
p1 = q.propose("CREATE INDEX idx_qd_name ON qd_scratch (name)", "index name", confidence=0.9, source="architect", recommendation_id="rec-0")
p2 = q.propose("DROP TABLE qd_scratch", "drop it", current_sql="CREATE TABLE qd_scratch (id int)", actor="bob")
p3 = q.propose("SELEC 1", "typo")
p4 = q.propose("SELECT * FROM qd_does_not_exist", "will fail at run time")
p5 = q.propose("DELETE FROM qd_scratch", "wipe", confidence=0.123456)


def attempt(label, fn):
    try:
        r = fn()
        log.append((label, "ok:" + r.status))
    except ReviewError as e:
        log.append((label, "refused:" + str(e).split(" (")[0] if label == "approve_unparseable" else "refused"))


attempt("apply_before_approval", lambda: q.apply(p1.proposal_id, "carol", confirm=True))
attempt("approve_1", lambda: q.approve(p1.proposal_id, "alice", "looks fine"))
attempt("apply_without_confirm", lambda: q.apply(p1.proposal_id, "carol", confirm=False))
attempt("apply_1", lambda: q.apply(p1.proposal_id, "carol", confirm=True))
attempt("apply_1_again", lambda: q.apply(p1.proposal_id, "carol", confirm=True))
attempt("approve_unparseable", lambda: q.approve(p3.proposal_id, "alice"))
attempt("reject_without_reason", lambda: q.reject(p2.proposal_id, "alice", "  "))
attempt("reject_2", lambda: q.reject(p2.proposal_id, "alice", "  too risky  "))
attempt("approve_rejected", lambda: q.approve(p2.proposal_id, "alice"))
attempt("approve_4", lambda: q.approve(p4.proposal_id, "alice"))
attempt("apply_4_fails", lambda: q.apply(p4.proposal_id, "carol", confirm=True))
attempt("approve_5_no_actor", lambda: q.approve(p5.proposal_id, ""))
q_off = ReviewQueue(db, target_db_factory=lambda name: db, review_mode=False)
attempt("apply_5_review_off", lambda: q_off.apply(p5.proposal_id, "dave", confirm=True))
log.append(("list_pending", [p.title for p in q.list("pending")]))
log.append(("list_all", [p.title for p in q.list()]))

# --- pg_stat_statements history store
R = pgss.StatementRow
rows = [R("SELECT * FROM users WHERE id = $1", 100, 250.5, 2.505, 1.25, 0.5, 20.0, 100, 900, 100, 11, 5, 10),
        R("INSERT INTO log (m) VALUES ($1), (',\"quoted\"')", 1000, 50.0, 0.05, 0.01, 0.01, 0.5, 1000, 0, 0, None, 5, 11),
        R("select\n  1", 1, 0.0, 0.0, 0.0, 0.0, 0.0, 1, 0, 0, 15, 5, 10)]
st = pgss.StatSnapshotStore(db)
t1, t2, t3 = datetime(2026, 1, 1, 0, 0, 0), datetime(2026, 1, 2, 12, 30, 15, 250000), datetime(2026, 1, 10, 0, 0, 0)
log.append(("stat_save", [st.save(rows, t1), st.save(rows[:2], t2), st.save(rows[:1], t3)]))
log.append(("captures", [[c[0].isoformat(), c[1], c[2]] for c in st.captures(10)]))
log.append(("latest", [str(st.latest_capture()), str(st.latest_capture(before=t3)), str(st.latest_capture(before=t1))]))
cap = st.load_capture(t1)
log.append(("load_capture", sorted([[list(map(str, k)), v.calls, v.total_exec_time_ms] for k, v in cap.items()])))
log.append(("export_all", st.export_csv(HERE / "stats_export.csv")))
log.append(("export_range", st.export_csv(HERE / "stats_export_range.csv", since=t2, until=t3)))
log.append(("prune_by_days", st.prune(retention_days=5, now=datetime(2026, 1, 11))))
log.append(("prune_none", st.prune(retention_days=None)))
log.append(("prune_before", st.prune(before=t2)))


def dump(table):
    rows = db.execute_raw(f"SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM qwen_dba.{table} t")
    return rows[0][0]


tables = {t: dump(t) for t in ["workload_snapshots", "recommendations", "eval_results", "proposed_writes", "review_audit", "stat_snapshots"]}
(HERE / "db_expected.json").write_bytes(json.dumps({"log": log, "tables": tables}, indent=1, ensure_ascii=True, sort_keys=True).encode("utf-8"))
for f in ("stats_export.csv", "stats_export_range.csv"):
    p = HERE / f
    p.write_bytes(p.read_bytes())
print("db golden written")
