SELECT e.at_ms, 1.0 AS value
FROM q.owner_events e
JOIN q.owner_docs d ON d.id = e.target_id
WHERE e.action = 'doc.open'
  AND e.surface IN ('web', 'android')
  AND e.status >= 500
  AND d.pr_number IS NOT NULL
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
