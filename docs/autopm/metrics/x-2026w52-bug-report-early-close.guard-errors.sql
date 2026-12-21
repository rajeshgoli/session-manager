WITH f AS (
  SELECT at_ms
  FROM q.owner_events
  WHERE action = 'bug.report'
    AND status >= 500
    AND at_ms >= :from_ms
    AND at_ms < :until_ms
)
SELECT f.at_ms,
       CASE WHEN f.at_ms - LAG(f.at_ms) OVER (ORDER BY f.at_ms) < 14 * 86400000 THEN 1.0 ELSE 0.0 END AS value
FROM f
