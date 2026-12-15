"""Missing data must not turn into persisted evaluation measurements."""

import json
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from qwen_dba.eval_harness import harness as evaluation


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
