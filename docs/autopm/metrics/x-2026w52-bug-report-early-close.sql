SELECT e.at_ms, CAST(e.duration_ms AS REAL) AS value
FROM q.owner_events e
WHERE e.action = 'bug.report'
  AND e.surface = 'web'
  AND e.status = 200
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
