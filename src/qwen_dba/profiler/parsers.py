"""Log parsers emit naive UTC timestamps to match workload snapshots.

Zone-free values are treated as UTC. US abbreviations use fixed offsets;
use numeric offsets for unambiguous input. Numeric epochs with 12 or more
digits are interpreted as milliseconds, shorter ones as seconds.
"""

import re
import json
import logging
from datetime import datetime, timezone
from typing import Iterator, Optional, Dict, Any
from pathlib import Path

from ..common.models import QueryLog, QuerySource


logger = logging.getLogger(__name__)

_PG_OFFSETS = {
    "UTC": "+00:00", "GMT": "+00:00",
    "EST": "-05:00", "EDT": "-04:00", "CST": "-06:00", "CDT": "-05:00",
    "MST": "-07:00", "MDT": "-06:00", "PST": "-08:00", "PDT": "-07:00",
}


class InvalidTimestamp(ValueError):
    pass


def _utc_timestamp(value: Any) -> datetime:
    """Return naive UTC for snapshot windows. Offset-free input is already UTC."""
    try:
        if isinstance(value, str):
            dt = datetime.fromisoformat(value[:-1] + '+00:00' if value.endswith('Z') else value)
        elif isinstance(value, (int, float)) and not isinstance(value, bool):
            # Contemporary epoch milliseconds have 12 or more digits.
            seconds = value / 1000 if abs(value) >= 100_000_000_000 else value
            dt = datetime.fromtimestamp(seconds, timezone.utc)
        else:
            raise ValueError
        if dt.tzinfo is None:
            return dt
        return dt.astimezone(timezone.utc).replace(tzinfo=None)
    except (ValueError, OverflowError, OSError) as exc:
        raise InvalidTimestamp("missing or invalid timestamp") from exc


class LogParser:
    """Base class for log parsers."""

    def parse_file(self, file_path: str) -> Iterator[QueryLog]:
        """Parse a log file and yield QueryLog entries."""
        raise NotImplementedError


class PostgresLogParser(LogParser):
    """Parser for PostgreSQL log files."""

    # Timestamp + pid + level prefix. Statement may be multi-line until next prefix.
    # Timezone kept (UTC, EST, +00, etc.).
    LINE_PREFIX = re.compile(
        r'^(?P<timestamp>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3})\s+(?P<tz>\S+)\s+'
        r'\[(?P<pid>\d+)\]\s+'
        r'(?P<level>\w+):\s+'
        r'(?P<body>.*)$'
    )
    DURATION_STATEMENT = re.compile(
        r'duration:\s*(?P<duration>[\d.]+)\s*ms\s+'
        r'(?:statement|(?:execute\s+(?P<exec_name>\S+))):\s*(?P<statement>.*)$',
        re.IGNORECASE | re.DOTALL,
    )

    def __init__(self, source: str = QuerySource.POSTGRES):
        """Initialize parser."""
        self.source = source

    def parse_file(self, file_path: str) -> Iterator[QueryLog]:
        """Parse PostgreSQL log file, including multi-line statements."""
        path = Path(file_path)
        if not path.exists():
            raise FileNotFoundError(f"Log file not found: {file_path}")

        with open(path, 'r') as f:
            lines = f.readlines()

        i = 0
        while i < len(lines):
            line = lines[i].rstrip('\n')
            m = self.LINE_PREFIX.match(line)
            if not m:
                i += 1
                continue

            body = m.group('body')
            # Accumulate continuation lines that do not start a new prefix
            i += 1
            while i < len(lines) and not self.LINE_PREFIX.match(lines[i]):
                body += '\n' + lines[i].rstrip('\n')
                i += 1

            dm = self.DURATION_STATEMENT.search(body)
            if not dm:
                continue

            try:
                tz = m.group('tz')
                offset = _PG_OFFSETS.get(tz.upper(), tz)
                if re.fullmatch(r'[+-][0-9]{2}', offset):
                    offset += ':00'
                elif re.fullmatch(r'[+-][0-9]{4}', offset):
                    offset = offset[:3] + ':' + offset[3:]
                if not re.fullmatch(r'[+-](?:[01][0-9]|2[0-3]):[0-5][0-9]', offset):
                    logger.warning("Skipping PostgreSQL entry with unknown timezone %s", tz)
                    continue
                timestamp = _utc_timestamp(m.group('timestamp') + offset)
                duration_ms = float(dm.group('duration'))
                query = (dm.group('statement') or '').strip()
                if not query:
                    continue

                # Keep timezone discoverable without breaking QueryLog schema
                # by stashing it in a trailing SQL comment when non-UTC.
                if tz and tz.upper() != 'UTC':
                    query = f"{query} /* pg_log_tz={tz} */"

                yield QueryLog(
                    timestamp=timestamp,
                    query=query,
                    execution_time_ms=duration_ms,
                    success=True,
                    source=self.source
                )
            except InvalidTimestamp as exc:
                logger.warning("Skipping PostgreSQL entry: %s", exc)
            except Exception as e:
                print(f"Error parsing log entry: {e}")
                continue


class JSONLogParser(LogParser):
    """Parser for JSON-formatted log files."""

    def __init__(self, source: str = QuerySource.APPLICATION):
        """Initialize parser."""
        self.source = source

    def parse_file(self, file_path: str) -> Iterator[QueryLog]:
        """Parse JSON log file (one JSON object per line)."""
        path = Path(file_path)
        if not path.exists():
            raise FileNotFoundError(f"Log file not found: {file_path}")

        with open(path, 'r') as f:
            for line_num, line in enumerate(f, 1):
                line = line.strip()
                if not line:
                    continue

                try:
                    entry = json.loads(line)
                    yield self._parse_entry(entry)
                except json.JSONDecodeError as e:
                    print(f"Error parsing JSON at line {line_num}: {e}")
                    continue
                except InvalidTimestamp as exc:
                    logger.warning("Skipping application entry: %s", exc)
                except Exception as e:
                    print(f"Error processing entry at line {line_num}: {e}")
                    continue

    def _parse_entry(self, entry: Dict[str, Any]) -> QueryLog:
        """Parse a single JSON log entry."""
        # Flexible field mapping - adjust based on your log format
        value = next((entry[key] for key in ('timestamp', 'time', 'ts')
                      if entry.get(key) not in (None, "")), None)
        timestamp = _utc_timestamp(value)

        return QueryLog(
            timestamp=timestamp,
            query=entry.get('query', ''),
            execution_time_ms=float(entry.get('duration_ms', 0) or entry.get('latency_ms', 0)),
            rows_returned=entry.get('rows_returned'),
            rows_scanned=entry.get('rows_scanned'),
            success=entry.get('success', True),
            error_message=entry.get('error'),
            source=self.source,
            database=entry.get('database'),
            user=entry.get('user')
        )


class VectorDBLogParser(LogParser):
    """Parser for vector database query logs."""

    def __init__(self):
        """Initialize parser."""
        self.source = QuerySource.VECTOR_DB

    def parse_file(self, file_path: str) -> Iterator[QueryLog]:
        """Parse vector DB log file (JSON format)."""
        path = Path(file_path)
        if not path.exists():
            raise FileNotFoundError(f"Log file not found: {file_path}")

        with open(path, 'r') as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue

                try:
                    entry = json.loads(line)

                    timestamp = _utc_timestamp(entry.get('timestamp'))

                    # Vector search queries are represented as JSON
                    query = json.dumps({
                        'collection': entry.get('collection'),
                        'query_vector': '[...]',  # Truncate actual vector
                        'top_k': entry.get('top_k'),
                        'filter': entry.get('filter')
                    })

                    yield QueryLog(
                        timestamp=timestamp,
                        query=query,
                        query_type="VECTOR_SEARCH",
                        execution_time_ms=float(entry.get('latency_ms', 0)),
                        rows_returned=entry.get('results_count'),
                        success=entry.get('status') == 'success',
                        error_message=entry.get('error'),
                        source=self.source
                    )

                except InvalidTimestamp as exc:
                    logger.warning("Skipping vector DB entry: %s", exc)
                except Exception as e:
                    print(f"Error parsing vector DB log entry: {e}")
                    continue


def get_parser(source_type: str, log_format: str = "standard") -> LogParser:
    """
    Get appropriate parser based on source type and format.

    Args:
        source_type: Type of log source (postgres, vector, application)
        log_format: Format of the logs (standard, json, csv)

    Returns:
        Appropriate LogParser instance
    """
    if source_type == "postgres_logs":
        if log_format == "json":
            return JSONLogParser(source=QuerySource.POSTGRES)
        return PostgresLogParser()
    elif source_type == "vector_logs":
        return VectorDBLogParser()
    elif source_type == "application_logs":
        return JSONLogParser(source=QuerySource.APPLICATION)
    else:
        raise ValueError(f"Unknown source type: {source_type}")
