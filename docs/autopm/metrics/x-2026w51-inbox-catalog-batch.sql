SELECT e.at_ms, CAST(e.duration_ms AS REAL) AS value
FROM q.owner_events e
WHERE e.action IN ('inbox.open', 'inbox.thread', 'inbox.agent', 'message.open')
  AND e.surface IN ('web', 'android')
  AND e.status IN (200, 307)
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
