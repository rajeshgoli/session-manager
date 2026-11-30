SELECT e.at_ms, CAST(e.duration_ms AS REAL) AS value
FROM q.owner_events e
JOIN q.owner_docs d ON d.id = e.target_id
WHERE e.action = 'doc.open'
  AND e.surface IN ('web', 'android')
  AND e.status = 200
  AND d.pr_number IS NOT NULL
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
