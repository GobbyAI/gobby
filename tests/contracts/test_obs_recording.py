"""Coverage of the OBS rows selected by docs/port/map-v2.md."""

import json
from pathlib import Path

CONTRACTS = Path(__file__).resolve().parent
OBS_CORPUS = CONTRACTS / "fixtures" / "obs" / "corpus.jsonl"
REUSED_HEALTH_FIXTURES = ("health_ok.json", "health_backend_down.json")

OWNED_ROWS = frozenset(
    {
        "HTTP GET /api/admin/config",
        "HTTP GET /api/admin/metrics",
        "HTTP GET /api/admin/stats",
        "HTTP GET /api/admin/status",
        "HTTP GET /api/admin/tokens/timeseries",
        "HTTP GET /api/admin/usage",
        "HTTP GET /api/admin/usage/ledger",
        "HTTP GET /api/feedback/entries",
        "HTTP GET /api/feedback/review/latest",
        "HTTP GET /api/feedback/review/{run_id}",
        "HTTP GET /api/feedback/review/{run_id}/observations",
        "HTTP GET /api/feedback/review/{run_id}/results",
        "HTTP GET /api/feedback/runs",
        "HTTP GET /api/feedback/status",
        "HTTP GET /api/metrics/current",
        "HTTP GET /api/metrics/snapshots",
        "HTTP GET /api/observations/unmodeled",
        "HTTP GET /api/traces",
        "HTTP GET /api/traces/{trace_id}",
        "HTTP POST /api/feedback/review",
        "MCP HTTP gobby:status",
        "MCP gobby-feedback:get_review_observations",
        "MCP gobby-feedback:get_review_results",
        "MCP gobby-feedback:submit_review",
        "MCP gobby-hub:hub_stats",
        "MCP gobby-metrics:cleanup_old_metrics",
        "MCP gobby-metrics:get_failing_tools",
        "MCP gobby-metrics:get_metrics_timeseries",
        "MCP gobby-metrics:get_provider_capacity",
        "MCP gobby-metrics:get_retention_stats",
        "MCP gobby-metrics:get_rule_metrics",
        "MCP gobby-metrics:get_session_tools",
        "MCP gobby-metrics:get_skill_metrics",
        "MCP gobby-metrics:get_tool_metrics",
        "MCP gobby-metrics:get_tool_success_rate",
        "MCP gobby-metrics:get_top_tools",
        "MCP gobby-metrics:get_usage_ledger",
        "MCP gobby-metrics:get_usage_report",
        "MCP gobby-metrics:reset_metrics",
        "MCP gobby-metrics:reset_tool_metrics",
    }
)


def test_obs_recording_covers_owned_rows() -> None:
    try:
        lines = OBS_CORPUS.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        lines = []

    recorded_rows = {json.loads(line)["ledger_key"] for line in lines if line.strip()}
    missing_rows = OWNED_ROWS - recorded_rows
    assert not missing_rows, "Missing OBS recordings:\n" + "\n".join(sorted(missing_rows))
    assert "HTTP GET /api/health" not in recorded_rows, "Reuse the existing health recordings"

    for filename in REUSED_HEALTH_FIXTURES:
        fixture = json.loads((CONTRACTS / "http" / filename).read_text(encoding="utf-8"))
        assert fixture["family"] == "health", filename
        assert fixture["request"]["method"] == "GET", filename
        assert fixture["request"]["path"] == "/api/health", filename
