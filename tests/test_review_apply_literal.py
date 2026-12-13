"""Approved SQL is run literally on apply: ``:word`` inside it is not a bind parameter (review L1).

Runs without Postgres: the queue's own DB is a fake that accepts every claim/finish/audit,
and the target is a real SQLAlchemy session on in-memory SQLite.
"""
from contextlib import contextmanager
from datetime import datetime
from types import SimpleNamespace

import pytest
from sqlalchemy import create_engine, text
from sqlalchemy.orm import sessionmaker

from qwen_dba.review.queue import Proposal, ReviewQueue


class _FakeMetricsDB:
    """Stands in for the metrics DB: every UPDATE hits exactly one row, inserts are ignored."""

    @contextmanager
    def get_session(self):
        yield SimpleNamespace(execute=lambda *a, **k: SimpleNamespace(rowcount=1))


class _SqliteTarget:
    def __init__(self):
        self.engine = create_engine("sqlite://")
        self.Session = sessionmaker(bind=self.engine)
        with self.engine.begin() as c:
            c.execute(text("CREATE TABLE review_target (id int primary key, v text)"))

    @contextmanager
    def get_session(self):
        s = self.Session()
        try:
            yield s
            s.commit()
        except Exception:
            s.rollback()
            raise
        finally:
            s.close()

    def value(self, row_id):
        with self.engine.connect() as c:
            return c.execute(text("SELECT v FROM review_target WHERE id = :i"), {"i": row_id}).scalar()


@pytest.mark.parametrize("literal", [
    "starts at :30",          # ':30' after a space is a bind param to text()
    '{"k":1}',                # the review's JSON example
    "a :b and :c::text",      # several, plus a '::' cast-looking piece inside the string
    "10:30",                  # not a bind param even before the fix; must stay unchanged
])
def test_apply_runs_approved_sql_literally(literal):
    target = _SqliteTarget()
    sql = "INSERT INTO review_target VALUES (1, '%s')" % literal
    proposal = Proposal(
        proposal_id="pw-test", status="approved", title="t", sql=sql, current_sql=None, confidence=None,
        source="manual", recommendation_id=None, target_db="primary", parse_ok=True, parse_error=None,
        destructive=[], created_at=datetime(2026, 1, 1))
    q = ReviewQueue(_FakeMetricsDB(), target_db_factory=lambda name: target, review_mode=True)
    q.get = lambda pid: proposal  # the fake DB stores nothing; the claim/finish UPDATEs report one row

    q.apply("pw-test", "ben", confirm=True)  # raised ReviewError("... bind parameter ...") before the fix

    assert target.value(1) == literal
