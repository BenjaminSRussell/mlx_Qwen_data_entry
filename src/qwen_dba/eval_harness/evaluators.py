"""Different evaluators for various metrics."""

import json
from decimal import Decimal
import math
from pathlib import Path
from typing import Dict, Any, List, Optional
from datetime import datetime

from sqlalchemy import text

from ..common.database import get_primary_db, get_metrics_db
from ..common.logger import logger
from ..review.sqlcheck import check_sql


class BaseEvaluator:
    """Base class for evaluators."""

    def evaluate(self) -> Dict[str, Any]:
        """Run evaluation and return metrics."""
        raise NotImplementedError


class RAGAccuracyEvaluator(BaseEvaluator):
    """Evaluates RAG (Retrieval-Augmented Generation) accuracy."""

    def __init__(self, dataset_path: str, metric: str = "mrr", use_db: bool = False):
        """
        Initialize RAG evaluator.

        Args:
            dataset_path: Path to golden evaluation dataset
            metric: Metric to use (mrr, precision_at_k, recall_at_k)
            use_db: Whether to initialize database connection (default: False)
        """
        self.dataset_path = dataset_path
        self.metric = metric
        self.db = get_primary_db() if use_db else None

    def load_dataset(self) -> List[Dict[str, Any]]:
        """Load evaluation dataset."""
        path = Path(self.dataset_path)
        if not path.exists():
            logger.warning(f"Dataset not found: {self.dataset_path}")
            return []

        with open(path, 'r') as f:
            return json.load(f)

    def calculate_mrr(self, results: List[Dict[str, Any]]) -> float:
        """
        Calculate Mean Reciprocal Rank.

        Args:
            results: List of evaluation results

        Returns:
            MRR score
        """
        reciprocal_ranks = []

        for result in results:
            retrieved_ids = result.get('retrieved', [])
            relevant_ids = result.get('relevant', [])

            # Find rank of first relevant item
            for rank, retrieved_id in enumerate(retrieved_ids, 1):
                if retrieved_id in relevant_ids:
                    reciprocal_ranks.append(1.0 / rank)
                    break
            else:
                reciprocal_ranks.append(0.0)

        return sum(reciprocal_ranks) / len(reciprocal_ranks) if reciprocal_ranks else 0.0

    def calculate_precision_at_k(
        self,
        results: List[Dict[str, Any]],
        k: int = 10
    ) -> float:
        """Calculate Precision@K."""
        precisions = []

        for result in results:
            retrieved_ids = result.get('retrieved', [])[:k]
            relevant_ids = result.get('relevant', [])

            if not retrieved_ids:
                precisions.append(0.0)
                continue

            relevant_retrieved = len(set(retrieved_ids) & set(relevant_ids))
            precisions.append(relevant_retrieved / len(retrieved_ids))

        return sum(precisions) / len(precisions) if precisions else 0.0

    def calculate_recall_at_k(
        self,
        results: List[Dict[str, Any]],
        k: int = 10
    ) -> float:
        """Calculate Recall@K."""
        recalls = []

        for result in results:
            retrieved_ids = result.get('retrieved', [])[:k]
            relevant_ids = result.get('relevant', [])

            if not relevant_ids:
                continue

            relevant_retrieved = len(set(retrieved_ids) & set(relevant_ids))
            recalls.append(relevant_retrieved / len(relevant_ids))

        return sum(recalls) / len(recalls) if recalls else 0.0

    def evaluate(self) -> Dict[str, Any]:
        """
        Run RAG accuracy evaluation.

        Returns:
            Dictionary of metrics
        """
        logger.info("Running RAG accuracy evaluation")

        dataset = self.load_dataset()
        if not dataset:
            return {
                "error": "No dataset available",
                "mrr": 0.0,
                "precision_at_10": 0.0,
                "recall_at_10": 0.0
            }

        # For Phase 1, we assume the dataset includes both queries and expected results
        # In production, you would execute queries and compare with expected results

        metrics = {
            "mrr": self.calculate_mrr(dataset),
            "precision_at_10": self.calculate_precision_at_k(dataset, k=10),
            "recall_at_10": self.calculate_recall_at_k(dataset, k=10),
            "test_count": len(dataset)
        }

        logger.info(f"RAG evaluation complete: MRR={metrics['mrr']:.4f}")

        return metrics


class SLOEvaluator(BaseEvaluator):
    """Evaluates SLO compliance."""

    def __init__(
        self,
        p95_threshold_ms: float = 500,
        p99_threshold_ms: float = 1000,
        error_rate_threshold: float = 0.001,
        use_db: bool = True
    ):
        """
        Initialize SLO evaluator.

        Args:
            p95_threshold_ms: P95 latency threshold
            p99_threshold_ms: P99 latency threshold
            error_rate_threshold: Error rate threshold
            use_db: Whether to initialize database connection (default: True)
        """
        self.p95_threshold_ms = p95_threshold_ms
        self.p99_threshold_ms = p99_threshold_ms
        self.error_rate_threshold = error_rate_threshold
        self.db = get_metrics_db() if use_db else None

    def get_recent_workload_metrics(self) -> Dict[str, Any]:
        """Get recent workload metrics from database."""
        sql = """
            SELECT
                AVG(p95_latency_ms) as avg_p95_latency,
                AVG(p99_latency_ms) as avg_p99_latency,
                AVG(error_rate) as avg_error_rate,
                SUM(execution_count) as total_queries,
                SUM(error_count) as total_errors
            FROM qwen_dba.workload_snapshots
            WHERE snapshot_timestamp >= NOW() - INTERVAL '1 hour'
        """

        result = self.db.execute_raw(sql)
        if not result:
            return {}

        row = result[0]
        return {
            'avg_p95_latency': float(row[0]) if row[0] else 0.0,
            'avg_p99_latency': float(row[1]) if row[1] else 0.0,
            'avg_error_rate': float(row[2]) if row[2] else 0.0,
            'total_queries': int(row[3]) if row[3] else 0,
            'total_errors': int(row[4]) if row[4] else 0
        }

    def evaluate(self) -> Dict[str, Any]:
        """
        Run SLO compliance evaluation.

        Returns:
            Dictionary of metrics and compliance status
        """
        logger.info("Running SLO compliance evaluation")

        metrics = self.get_recent_workload_metrics()

        if not metrics:
            return {
                "error": "No workload data available",
                "slo_passed": False
            }

        # Check SLO compliance
        violations = {}
        slo_passed = True

        if metrics['avg_p95_latency'] > self.p95_threshold_ms:
            violations['p95_latency'] = {
                'actual': metrics['avg_p95_latency'],
                'threshold': self.p95_threshold_ms
            }
            slo_passed = False

        if metrics['avg_p99_latency'] > self.p99_threshold_ms:
            violations['p99_latency'] = {
                'actual': metrics['avg_p99_latency'],
                'threshold': self.p99_threshold_ms
            }
            slo_passed = False

        if metrics['avg_error_rate'] > self.error_rate_threshold:
            violations['error_rate'] = {
                'actual': metrics['avg_error_rate'],
                'threshold': self.error_rate_threshold
            }
            slo_passed = False

        result = {
            'slo_passed': slo_passed,
            'violations': violations,
            'p95_latency_ms': metrics['avg_p95_latency'],
            'p99_latency_ms': metrics['avg_p99_latency'],
            'error_rate': metrics['avg_error_rate'],
            'total_queries': metrics['total_queries'],
            'total_errors': metrics['total_errors']
        }

        logger.info(f"SLO evaluation complete: {'PASSED' if slo_passed else 'FAILED'}")

        return result


# eval_results.overall_score is NUMERIC(10, 6); PostgreSQL rounds ties away from zero.
_BUSINESS_SCORE_OVERFLOW = Decimal("9999.9999995")


class BusinessMetricsEvaluator(BaseEvaluator):
    """Evaluate a configured scalar query, never a placeholder."""

    def __init__(
        self, metric_name: str = "search_relevance", use_db: bool = False, *,
        score_query: Optional[str] = None,
    ):
        self.metric_name = metric_name
        self.score_query = score_query
        self.db = get_primary_db() if use_db else None

    def evaluate(self) -> Optional[Dict[str, Any]]:
        query = self.score_query
        if not isinstance(query, str) or not query.strip():
            logger.warning("Business metric skipped: no score_query configured")
            return None
        check = check_sql(query)
        if not check.ok or check.statement_types != ["SelectStmt"]:
            logger.warning("Business metric skipped: score_query must be a single SELECT")
            return None

        try:
            db = self.db if self.db is not None else get_primary_db()
            with db.get_session() as session:
                session.execute(text("SET TRANSACTION READ ONLY"))
                session.execute(text("SET LOCAL statement_timeout = '5s'"))
                result = session.connection().exec_driver_sql(
                    query, execution_options={"no_parameters": True}
                )
                rows = result.fetchmany(2)
                if len(rows) != 1 or len(rows[0]) != 1:
                    logger.warning("Business metric skipped: expected one row and one column")
                    return None
                value = rows[0][0]
                if isinstance(value, bool) or not isinstance(value, (int, float, Decimal)):
                    logger.warning("Business metric skipped: expected a finite number")
                    return None
                score = float(value)
                if not math.isfinite(score):
                    logger.warning("Business metric skipped: expected a finite number")
                    return None
                if Decimal(str(score)).copy_abs() >= _BUSINESS_SCORE_OVERFLOW:
                    logger.warning("Business metric skipped: score exceeds evaluation history precision")
                    return None
        except Exception as error:
            # Driver exceptions can include SQL text and connection details.
            logger.warning(f"Business metric skipped: score query failed ({type(error).__name__})")
            return None

        return {"metric_name": self.metric_name, "score": score}
