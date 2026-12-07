SELECT e.at_ms, 1.0 AS value
FROM q.owner_events e
WHERE e.action = 'artifact.list'
  AND e.surface IN ('web', 'android')
  AND e.status >= 500
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
