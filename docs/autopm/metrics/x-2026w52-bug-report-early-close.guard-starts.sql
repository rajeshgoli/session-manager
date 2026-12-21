WITH f AS (
  SELECT CAST((julianday(created_at) - 2440587.5) * 86400000 AS INTEGER) AS at_ms
  FROM bugs.bug_reports
  WHERE (start_state = 'failed'
    OR (start_state = 'starting' AND julianday(created_at) < julianday('now', '-10 minutes')))
    AND created_at >= strftime('%Y-%m-%dT%H:%M:%S', :from_ms / 1000, 'unixepoch')
    AND created_at <  strftime('%Y-%m-%dT%H:%M:%S', :until_ms / 1000, 'unixepoch')
)
SELECT f.at_ms,
       CASE WHEN f.at_ms - LAG(f.at_ms) OVER (ORDER BY f.at_ms) < 14 * 86400000 THEN 1.0 ELSE 0.0 END AS value
FROM f
