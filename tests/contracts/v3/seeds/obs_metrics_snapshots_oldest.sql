-- Two snapshots older than any the daemon writes after it starts, so the oldest-first
-- page of one returns the first of them.
INSERT INTO metric_snapshots ("timestamp", metrics_json)
VALUES
  (now() - interval '23 hours', '{"counters": {"synthetic_counter": {"value": 3, "labels": {}}}, "gauges": {}, "histograms": {}, "uptime_seconds": 10.0}'),
  (now() - interval '22 hours', '{"counters": {"synthetic_counter": {"value": 4, "labels": {}}}, "gauges": {}, "histograms": {}, "uptime_seconds": 70.0}');
