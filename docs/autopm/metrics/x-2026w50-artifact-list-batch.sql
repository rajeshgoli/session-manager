SELECT e.at_ms, CAST(e.duration_ms AS REAL) AS value
FROM q.owner_events e
WHERE e.action = 'artifact.list'
  AND e.surface IN ('web', 'android')
  AND e.status = 200
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
