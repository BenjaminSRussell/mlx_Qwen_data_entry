from datetime import datetime
import json

import pytest

from qwen_dba.profiler.aggregator import WorkloadAggregator
from qwen_dba.profiler.parsers import JSONLogParser, PostgresLogParser, VectorDBLogParser


def parse(parser, path, text):
    path.write_text(text)
    return list(parser.parse_file(str(path)))


def pg_line(zone):
    return f"1970-01-01 12:00:00.000 {zone} [1] LOG: duration: 1 ms statement: SELECT 1\n"


@pytest.mark.parametrize("zone,hour,minute", [
    ("EST", 17, 0), ("UTC", 12, 0), ("+00", 12, 0),
    ("+0530", 6, 30), ("-03:30", 15, 30),
])
def test_postgres_offsets(tmp_path, zone, hour, minute):
    row, = parse(PostgresLogParser(), tmp_path / "pg", pg_line(zone))
    assert row.timestamp == datetime(1970, 1, 1, hour, minute)


@pytest.mark.parametrize("value,seconds", [
    (0, 0), (1700000000, 1700000000), (1700000000123, 1700000000.123),
    ("1970-01-01T02:00:00+02:00", 0),
])
def test_application_times(tmp_path, value, seconds):
    row, = parse(JSONLogParser(), tmp_path / "app", json.dumps({"ts": value, "query": "SELECT 1"}))
    assert (row.timestamp - datetime(1970, 1, 1)).total_seconds() == seconds


def test_mixed_window(tmp_path):
    logs = parse(PostgresLogParser(), tmp_path / "pg", pg_line("EST"))
    logs += parse(JSONLogParser(), tmp_path / "app", '{"time":"1970-01-01 17:00:00","query":"SELECT 2"}')
    logs += parse(VectorDBLogParser(), tmp_path / "vec", '{"timestamp":"1970-01-01T17:00:00Z"}')
    snapshots = WorkloadAggregator(min_query_count=1).aggregate(logs)
    assert sum(s.execution_count for s in snapshots) == 3


def test_bad_timestamps_are_skipped(tmp_path, caplog):
    assert not parse(PostgresLogParser(), tmp_path / "pg", pg_line("XYZ"))
    assert not parse(JSONLogParser(), tmp_path / "app", '{"time":"bad"}')
    assert not parse(VectorDBLogParser(), tmp_path / "vec", '{}')
    assert len(caplog.records) == 3


@pytest.mark.parametrize("value", [None, ""])
def test_empty_timestamp_falls_back_to_time(tmp_path, value):
    entry = {"timestamp": value, "time": "2025-01-01 12:00:00", "query": "SELECT 1"}
    row, = parse(JSONLogParser(), tmp_path / "app", json.dumps(entry))
    assert row.timestamp == datetime(2025, 1, 1, 12)
