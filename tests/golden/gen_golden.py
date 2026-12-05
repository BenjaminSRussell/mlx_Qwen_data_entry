#!/usr/bin/env python3
"""Regenerate the golden fixtures from the ORIGINAL Python implementation (src/qwen_dba, unchanged).
The Rust tests in ``tests/parity.rs`` must reproduce them.

    PYTHONUTF8=1 python tests/golden/gen_golden.py   # needs pydantic only (no Postgres, no MLX)

Only run this when the Python behaviour is meant to change; otherwise the fixtures are the contract.
"""
import json
import sys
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


# Import the pure modules without running package __init__ files (they pull in MLX / the database layer).
_pkg("qwen_dba", PKG)
for sub in ("common", "profiler", "architect", "eval_harness", "review"):
    _pkg(f"qwen_dba.{sub}", PKG / sub)
import logging  # noqa: E402

_log = types.ModuleType("qwen_dba.common.logger")
_log.logger = logging.getLogger("golden")
sys.modules["qwen_dba.common.logger"] = _log
_db = types.ModuleType("qwen_dba.common.database")
_db.get_primary_db = _db.get_metrics_db = lambda: None
sys.modules["qwen_dba.common.database"] = _db

from qwen_dba.common.models import EvalResult, WorkloadSnapshot  # noqa: E402
from qwen_dba.profiler import aggregator, parsers, pg_stat_statements as pgss  # noqa: E402
from qwen_dba.profiler.fingerprint import QueryFingerprinter  # noqa: E402
from qwen_dba.architect import prompt_builder, stub  # noqa: E402
from qwen_dba.eval_harness import evaluators  # noqa: E402

from qwen_dba.review import sqlcheck  # noqa: E402
import pglast  # noqa: E402

FIXED = datetime(2026, 3, 4, 5, 6, 7, 890123)


def dump(m):
    return json.loads(m.model_dump_json())


def fingerprints():
    sqls = [
        "SELECT * FROM users WHERE id = 42",
        "select  a,b\nFROM   t1  WHERE x IN (1,2,3) AND y = 'it''s'",
        'SELECT "Users".id, 1.5 FROM "Users" WHERE name = \'x\'',
        "INSERT INTO orders (a, b) VALUES (1, 'x'), (2, 'y'), (3, 'z')",
        "UPDATE accounts SET balance = balance - 10.50 WHERE id = 7;",
        "DELETE FROM sessions WHERE expires < now() - interval '1 day'",
        "SELECT EXTRACT(YEAR FROM created_at) FROM events",
        "SELECT a FROM s1.t1 JOIN s2.t2 ON t1.id = t2.id LEFT JOIN t3 USING (id)",
        "WITH c AS (SELECT 1) SELECT * FROM c",
        "EXPLAIN ANALYZE SELECT 1",
        "  \n  SELECT   1e5, 0x1F, -3, +4.5e-3  ",
        "SELECT * FROM t WHERE a = $1 AND b = $2",
        "SELECT * FROM t -- trailing comment\nWHERE z = 1 /* block */",
        "SELECT éè FROM café WHERE n = '☃'",
        "",
        "COMMIT",
        "CREATE TABLE t (id int)",
        "SELECT * FROM t WHERE x = TRUE AND y IS NULL",
    ]
    out = []
    for flags in [dict(), dict(normalize_literals=False), dict(normalize_whitespace=False), dict(case_insensitive=False)]:
        f = QueryFingerprinter(**flags)
        for s in sqls:
            out.append({"flags": flags, "sql": s, "fingerprint": f.fingerprint(s), "hash": f.get_query_hash(s),
                        "type": f.extract_query_type(s), "tables": f.extract_tables(s)})
    return out


PG_LOG = (
    "2025-01-09 12:34:56.789 EST [12345] LOG:  duration: 12.3 ms  statement: SELECT id\n"
    "FROM users\n"
    "WHERE active = true\n"
    "2025-01-09 12:35:00.000 UTC [12346] LOG:  duration: 1.0 ms  execute <unnamed>: SELECT 1\n"
    "garbage line\n"
    "2025-01-09 12:35:01.500 UTC [12346] LOG:  connection received\n"
    "2025-01-09 12:35:02.250 +01 [1] LOG:  duration: 2000 ms  statement:   \n"
    "2025-01-09 12:36:00.001 UTC [2] LOG:  duration: 7.5 ms  statement: UPDATE t SET a = 1;\n"
    "2025-01-09 12:37:00.123456 UTC [2] LOG:  duration: 7.5 ms  statement: SELECT 2\n"
    "2025-01-09 12:38:00.000 utc [3] ERROR:  duration: 0.25 ms  execute S_1: SELECT é\n"
)
JSON_LOG = "\n".join([
    json.dumps({"timestamp": "2025-02-01T10:00:00.000Z", "query": "SELECT 1", "duration_ms": 12.5, "rows_returned": 3,
                "rows_scanned": 100, "success": True, "database": "d", "user": "u"}),
    json.dumps({"time": "2025-02-01 10:00:01", "query": "SELECT 2", "latency_ms": 7}),
    json.dumps({"ts": "2025-02-01T10:00:02", "query": "SELECT 3", "duration_ms": "3.5", "success": False, "error": "boom"}),
    "not json",
    "",
    json.dumps({"timestamp": "2025-02-01T10:00:03", "duration_ms": 1}),
    json.dumps({"timestamp": "2025-02-01T10:00:04", "query": "SELECT 4", "duration_ms": 1, "rows_returned": "5", "success": "no"}),
    json.dumps({"timestamp": "2025-02-01T10:00:05", "query": "SELECT 5", "duration_ms": 0, "latency_ms": 9}),
]) + "\n"
VEC_LOG = "\n".join([
    json.dumps({"timestamp": "2025-03-01T10:00:00Z", "collection": "docs", "top_k": 5, "filter": {"a": 1}, "latency_ms": 4.5,
                "results_count": 5, "status": "success"}),
    json.dumps({"timestamp": "2025-03-01T10:00:01+00:00", "collection": "docs", "top_k": 10, "latency_ms": 9.25,
                "results_count": 0, "status": "error", "error": "timeout"}),
    json.dumps({"timestamp": "2025-03-01T11:00:01+02:00", "collection": "café", "top_k": 1, "latency_ms": 1}),
    "{bad",
]) + "\n"


def parse_all(tmp):
    res = {}
    for name, text, parser in [("pg", PG_LOG, parsers.PostgresLogParser()), ("json", JSON_LOG, parsers.JSONLogParser()),
                               ("vec", VEC_LOG, parsers.VectorDBLogParser())]:
        p = tmp / f"{name}.log"
        p.write_bytes(text.encode("utf-8"))
        res[name] = [json.loads(l.model_dump_json()) for l in parser.parse_file(str(p))]
    return res


def workload(tmp):
    lines = []
    base = datetime(2025, 5, 1, 12, 0, 0)
    import random
    rnd = random.Random(7)
    shapes = [("SELECT * FROM users WHERE id = {}", 40), ("UPDATE t SET a = {} WHERE b = 1", 12),
              ("SELECT name FROM orders WHERE total > {}", 6), ("INSERT INTO log (m) VALUES ({})", 5),
              ("SELECT 1 FROM rare WHERE x = {}", 2)]
    for sql, n in shapes:
        for i in range(n):
            t = base.replace(minute=rnd.randrange(0, 60), second=rnd.randrange(0, 60))
            lines.append({"timestamp": t.strftime("%Y-%m-%dT%H:%M:%S"), "query": sql.format(rnd.randrange(1000)),
                          "duration_ms": round(rnd.random() * 100, 3), "rows_returned": rnd.randrange(0, 50),
                          "rows_scanned": rnd.randrange(0, 500), "success": rnd.random() > 0.1})
    lines.append({"timestamp": "2025-04-30T09:00:00", "query": "SELECT old FROM ancient", "duration_ms": 1})  # outside window
    return "\n".join(json.dumps(l) for l in lines) + "\n"


SQL_CASES = [
    "SELECT 1", "select a, b from t where x = 1", "CREATE INDEX idx_t_a ON t (a)", "CREATE INDEX CONCURRENTLY i ON t (a, b) WHERE c",
    "DROP TABLE t", "DROP INDEX i", "DROP VIEW v", "DROP SCHEMA s CASCADE", "TRUNCATE t", "TRUNCATE a, b",
    "DELETE FROM t", "DELETE FROM t WHERE id = 1", "UPDATE t SET a = 1", "UPDATE t SET a = 1 WHERE b = 2",
    "ALTER TABLE t DROP COLUMN c", "ALTER TABLE t ALTER COLUMN c TYPE bigint", "ALTER TABLE t ADD COLUMN c int",
    "ALTER TABLE t DROP CONSTRAINT k", "ALTER TABLE t ALTER COLUMN c DROP NOT NULL", "ALTER TABLE t ADD COLUMN c int, DROP COLUMN d",
    "ALTER SYSTEM SET work_mem = '64MB'", "SET work_mem = '64MB'", "VACUUM ANALYZE t", "EXPLAIN (ANALYZE, BUFFERS) SELECT 1",
    "INSERT INTO t (a) VALUES (1)", "INSERT INTO t SELECT * FROM u ON CONFLICT DO NOTHING",
    "BEGIN; DROP TABLE a; DELETE FROM b; COMMIT;", "SELECT 1; SELECT 2", "CREATE TABLE t (id serial PRIMARY KEY, n text)",
    "WITH c AS (SELECT 1) SELECT * FROM c", "SELEC 1", "SELECT FROM WHERE", "SELECT * FROM", "CREATE INDEX ON", "DROP",
    "", "   ", "-- only a comment", "/* nothing */ ;", ";", "SELECT 'unterminated", "SELECT é FROM café",
    "COMMENT ON TABLE t IS 'x'", "GRANT SELECT ON t TO r", "CREATE EXTENSION IF NOT EXISTS pg_stat_statements",
    "DROP TABLE IF EXISTS a, b CASCADE", "CREATE OR REPLACE VIEW v AS SELECT 1", "REINDEX TABLE t", "ANALYZE",
]


def sql_cases():
    out = []
    for sql in SQL_CASES:
        c = sqlcheck.check_sql(sql)
        try:
            fp = pglast.fingerprint(sql)
        except Exception:
            fp = None
        out.append({"sql": sql, "ok": c.ok, "error": c.error, "statement_types": c.statement_types,
                    "destructive": c.destructive, "normalized": c.normalized, "fingerprint": fp})
    diffs = []
    for cur, new in [(None, "CREATE INDEX i ON t (a)"), ("CREATE INDEX i ON t (a)", "CREATE INDEX i ON t (a, b)"),
                     ("select 1", "SELECT   1"), ("SELECT 1", "SELECT 1"), (None, "not sql at all"),
                     ("ALTER TABLE t ADD COLUMN c int", "ALTER TABLE t ADD COLUMN c bigint"), ("", "SELECT a, b, c FROM t WHERE x > 1"),
                     ("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10", "l1\nl2\nl3\nl4\nX5\nl6\nl7\nl8\nl9\nl10"),
                     ("a\nb\nc", "a\nc"), ("a  \nb", "a\nb\nc  "), ("x\ny\nz", "q"),
                     ("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14", "0\n1\n2\n3\n4\n5\n6\nSEVEN\n8\n9\n10\n11\n12\n13\n14\n15")]:
        diffs.append({"current": cur, "proposed": new, "diff": sqlcheck.render_diff(cur, new)})
    return {"checks": out, "diffs": diffs}


def pgss_rows():
    R = pgss.StatementRow
    return [
        R("SELECT * FROM users WHERE id = $1", 100, 250.5, 2.505, 1.25, 0.5, 20.0, 100, 900, 100, 11, 5, 10),
        R("SELECT * FROM users WHERE id = 42", 50, 100.0, 2.0, 0.5, 1.0, 5.0, 50, 400, 20, 12, 5, 10),
        R("UPDATE t SET a = $1 WHERE b = $2", 10, 90.0, 9.0, 3.0, 4.0, 15.0, 10, 30, 5, 13, 5, 10),
        R("INSERT INTO log (m) VALUES ($1)", 1000, 50.0, 0.05, 0.01, 0.01, 0.5, 1000, 0, 0, 14, 5, 11),
        R("SELECT 1", 1, 0.0, 0.0, 0.0, 0.0, 0.0, 1, 0, 0, None, 5, 10),
        R("SELECT pg_sleep($1)", 3, 3000.0, 1000.0, 0.0, 1000.0, 1000.0, 3, 0, 0, 15, 5, 10),
    ]


def pgss_cases():
    R = pgss.StatementRow
    rows = pgss_rows()
    prev = {r.key: r for r in [
        R("SELECT * FROM users WHERE id = $1", 40, 90.5, 2.2625, 1.0, 0.5, 18.0, 40, 300, 40, 11, 5, 10),
        R("UPDATE t SET a = $1 WHERE b = $2", 10, 90.0, 9.0, 3.0, 4.0, 15.0, 10, 30, 5, 13, 5, 10),   # no new calls
        R("INSERT INTO log (m) VALUES ($1)", 5000, 900.0, 0.18, 0.02, 0.01, 0.9, 5000, 10, 10, 14, 5, 11),  # went backwards
        R("SELECT 1", 1, 0.0, 0.0, 0.0, 0.0, 0.0, 1, 0, 0, None, 5, 10),
    ]}
    fp = QueryFingerprinter()
    dump_row = lambda r: {k: getattr(r, k) for k in r.__dataclass_fields__}
    deltas = pgss.delta_rows(rows, prev)
    out = {"rows": [dump_row(r) for r in rows], "previous": [dump_row(r) for r in prev.values()],
           "delta": [dump_row(r) for r in deltas], "delta_none": [dump_row(r) for r in pgss.delta_rows(rows, None)]}
    ts = datetime(2026, 1, 2, 3, 4, 5)
    out["snapshots"] = {}
    for name, rs, minc in [("all", rows, 1), ("min50", rows, 50), ("delta", deltas, 1)]:
        out["snapshots"][name] = [dump(s) for s in pgss.rows_to_snapshots(rs, fp, FIXED, ts, FIXED, min_calls=minc)]
    return out


def main():
    import tempfile
    tmp = Path(tempfile.mkdtemp())
    out = {}
    out["fingerprints"] = fingerprints()
    (HERE / "pg_log.txt").write_bytes(PG_LOG.encode("utf-8"))
    (HERE / "app.jsonl").write_bytes(JSON_LOG.encode("utf-8"))
    (HERE / "vec.jsonl").write_bytes(VEC_LOG.encode("utf-8"))
    out["parsed"] = parse_all(tmp)

    wl = workload(tmp)
    (HERE / "workload.jsonl").write_bytes(wl.encode("utf-8"))
    p = tmp / "wl.jsonl"
    p.write_bytes(wl.encode("utf-8"))
    out["aggregate"] = []
    for window, minc in [(60, 5), (30, 1), (60, 10), (5, 1)]:
        logs = list(parsers.JSONLogParser().parse_file(str(p)))
        snaps = aggregator.WorkloadAggregator(window_minutes=window, min_query_count=minc).aggregate(logs, FIXED)
        out["aggregate"].append({"window": window, "min_count": minc, "snapshots": [dump(s) for s in snaps]})
    snaps = [WorkloadSnapshot.model_validate(s) for s in out["aggregate"][1]["snapshots"]]

    evals = [
        {"eval_timestamp": "2026-01-01T00:00:00", "eval_type": "slo", "overall_score": 0.91234, "p95_latency_ms": 123.456,
         "p99_latency_ms": 0, "rag_mrr": 0.5, "slo_passed": False, "slo_violations": {"p95_latency": {"actual": 1}, "error_rate": {}}},
        {"eval_timestamp": "2026-01-02T03:04:05.250000", "eval_type": "rag", "slo_passed": True},
    ]
    schema = {"tables": [{"name": "users", "columns": [{"name": f"c{i}", "type": "int"} for i in range(7)]}, {"name": "t2"}],
              "indexes": [{"name": f"ix{i}", "table": "users"} for i in range(22)]}
    config = {"shared_buffers": "4GB", "jit": False, "work_mem": 64, "x": None, "r": 0.5}

    class _DT(datetime):
        @classmethod
        def utcnow(cls):
            return FIXED
    prompt_builder.datetime = _DT
    stub.datetime = _DT
    stub.uuid = types.SimpleNamespace(uuid4=lambda: uuid.UUID("12345678-1234-5678-1234-567812345678"))

    ev = [EvalResult.model_validate(e) for e in evals]
    cases = []
    for kw, args in [
        (dict(), dict()),
        (dict(max_workload_entries=2), dict(eval_results=ev, schema_info=schema, current_config=config, focus_areas=["indexes", "vector"])),
        (dict(include_workload_stats=False), dict(eval_results=ev)),
        (dict(include_schema=False, include_current_config=False), dict(schema_info=schema, current_config=config)),
    ]:
        b = prompt_builder.PromptBuilder(**kw)
        cases.append({"builder": kw, "has_evals": "eval_results" in args, "has_schema": "schema_info" in args,
                      "has_config": "current_config" in args, "focus": args.get("focus_areas", []),
                      "prompt": b.build_analysis_prompt(snaps, **args)})
    cases.append({"builder": {}, "snapshots": "empty", "prompt": prompt_builder.PromptBuilder().build_analysis_prompt([])})
    out["prompts"] = cases
    out["system_prompt"] = prompt_builder.PromptBuilder().build_system_prompt()
    out["snapshots_for_prompt"] = [dump(s) for s in snaps]
    out["evals"] = evals

    # evaluators (pure parts)
    ds = [
        {"retrieved": ["a", "b", "c"], "relevant": ["a"]},
        {"retrieved": ["x", "b", "c", "d"], "relevant": ["c", "d", "zz"]},
        {"retrieved": [], "relevant": ["q"]},
        {"retrieved": ["a", "a", "b"], "relevant": []},
        {"retrieved": list("abcdefghijklmnop"), "relevant": ["p", "a", "k"]},
        {},
    ]
    (HERE / "rag.json").write_text(json.dumps(ds), encoding="utf-8")
    r = evaluators.RAGAccuracyEvaluator(str(HERE / "rag.json"))
    out["rag"] = {"metrics": r.evaluate(), "mrr": r.calculate_mrr(ds), "p3": r.calculate_precision_at_k(ds, 3),
                  "r3": r.calculate_recall_at_k(ds, 3), "empty": evaluators.RAGAccuracyEvaluator(str(HERE / "nope.json")).evaluate()}
    out["rag_sample"] = evaluators.RAGAccuracyEvaluator(str(ROOT / "examples" / "sample_rag_dataset.json")).evaluate()
    slo = []
    for m in [dict(avg_p95_latency=100.0, avg_p99_latency=200.0, avg_error_rate=0.0, total_queries=10, total_errors=0),
              dict(avg_p95_latency=600.0, avg_p99_latency=1200.0, avg_error_rate=0.01, total_queries=10, total_errors=1),
              dict(avg_p95_latency=500.0, avg_p99_latency=1000.0, avg_error_rate=0.001, total_queries=0, total_errors=0),
              dict(avg_p95_latency=500.5, avg_p99_latency=0.0, avg_error_rate=0.0, total_queries=1, total_errors=0)]:
        e = evaluators.SLOEvaluator(use_db=False)
        e.get_recent_workload_metrics = lambda m=m: m
        slo.append({"metrics": m, "result": e.evaluate()})
    out["slo"] = slo

    # stub architect
    st = []
    for case in [snaps, snaps[:1], [], [WorkloadSnapshot.model_validate(dict(s, example_query=None)) for s in out["aggregate"][1]["snapshots"][:2]]]:
        rec = stub.StubArchitect().generate_recommendation(workload_snapshots=case)
        st.append({"snapshots": [dump(s) for s in case], "recommendation": dump(rec)})
    ins = dict(out["aggregate"][1]["snapshots"][0], query_type="insert", example_query="INSERT INTO t VALUES (1);;  ")
    st.append({"snapshots": [ins], "recommendation": dump(stub.StubArchitect().generate_recommendation(
        workload_snapshots=[WorkloadSnapshot.model_validate(ins)]))})
    out["stub"] = st
    out["sqlcheck"] = sql_cases()
    out["pgss"] = pgss_cases()
    (HERE / "expected.json").write_bytes(json.dumps(out, indent=1, ensure_ascii=True).encode("utf-8"))
    print("golden fixtures written to", HERE)


if __name__ == "__main__":
    main()
