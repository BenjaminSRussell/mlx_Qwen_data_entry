"""Missing data must not turn into persisted evaluation measurements."""

import json
from contextlib import nullcontext
from decimal import Decimal
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from qwen_dba.eval_harness import harness as evaluation
from qwen_dba.eval_harness import evaluators


def stub_harness(monkeypatch, dataset, business=None):
    datasets = {"rag_accuracy": {"path": str(dataset)}}
    if business is not None:
        datasets["business_metrics"] = business
    config = SimpleNamespace(eval_harness=SimpleNamespace(datasets=datasets, slos={}))
    db = Mock()
    monkeypatch.setattr(evaluation, "get_config", lambda: config)
    monkeypatch.setattr(evaluation, "get_metrics_db", lambda: db)
    monkeypatch.setattr(evaluation.SLOEvaluator, "evaluate", lambda self: {"slo_passed": True})
    return evaluation.EvalHarness(), db


@pytest.mark.parametrize("dataset_present", [False, True])
def test_empty_or_missing_data_does_not_persist_a_score(tmp_path, monkeypatch, dataset_present):
    dataset = tmp_path / "rag.json"
    if dataset_present:
        dataset.write_text("[]", encoding="utf-8")
    harness, db = stub_harness(monkeypatch, dataset, {"enabled": True})

    assert [result.eval_type for result in harness.run_all()] == ["slo_check"]
    rows = [call.args[1] for call in db.execute_raw.call_args_list]
    assert [row["eval_type"] for row in rows] == ["slo_check"]


def test_a_measured_zero_is_still_saved(tmp_path, monkeypatch):
    dataset = tmp_path / "rag.json"
    dataset.write_text(json.dumps([{"retrieved": ["wrong"], "relevant": ["right"]}]), encoding="utf-8")
    harness, db = stub_harness(monkeypatch, dataset)

    results = harness.run_all()
    assert results[0].overall_score == 0.0
    assert results[0].test_count == 1
    assert db.execute_raw.call_args_list[0].args[1]["overall_score"] == 0.0


def test_the_prompt_shows_a_measured_zero(tmp_path, monkeypatch):
    from qwen_dba.architect.prompt_builder import PromptBuilder

    dataset = tmp_path / "rag.json"
    dataset.write_text('[{"retrieved": ["wrong"], "relevant": ["right"]}]', encoding="utf-8")
    harness, _ = stub_harness(monkeypatch, dataset)

    summary = PromptBuilder().build_eval_summary([harness.run_rag_evaluation()])
    assert "- Overall Score: 0.0000" in summary
    assert "- RAG MRR: 0.0000" in summary

def stub_business_db(monkeypatch, value):
    connection = Mock()
    connection.exec_driver_sql.return_value.fetchmany.return_value = [(value,)]
    db = Mock()
    db.get_session.return_value = nullcontext(Mock(connection=lambda: connection))
    monkeypatch.setattr(evaluators, "get_primary_db", lambda: db)
    return connection


def test_business_metric_executes_literal_sql_without_driver_parameters(monkeypatch):
    query = "SELECT 5 % 2"
    connection = stub_business_db(monkeypatch, 1)
    evaluator = evaluators.BusinessMetricsEvaluator(score_query=query)

    assert evaluator.evaluate() == {"metric_name": "search_relevance", "score": 1.0}
    connection.exec_driver_sql.assert_called_once_with(query, execution_options={"no_parameters": True})


@pytest.mark.parametrize("score, saved", [
    (Decimal("9999.999999"), True),
    (Decimal("9999.9999994"), True),
    (Decimal("9999.9999995"), False),
    (Decimal("-9999.9999995"), False),
    (10_000, False),
])
def test_business_metric_respects_storage_precision(tmp_path, monkeypatch, score, saved):
    stub_business_db(monkeypatch, score)
    harness, db = stub_harness(
        monkeypatch, tmp_path / "rag.json", {"enabled": True, "score_query": "SELECT 1"}
    )

    results = harness.run_all()
    business = [r for r in results if r.eval_type == "business_metrics"]
    written = [call.args[1] for call in db.execute_raw.call_args_list if call.args[1]["eval_type"] == "business_metrics"]
    assert len(business) == len(written) == int(saved)
    if saved:
        assert written[0]["overall_score"] == float(score)
