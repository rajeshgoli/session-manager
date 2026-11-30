SELECT e.at_ms, CAST(e.duration_ms AS REAL) AS value
FROM q.owner_events e
WHERE e.action = 'doc.open'
  AND e.surface IN ('web', 'android')
  AND e.status = 200
  AND EXISTS (
    SELECT 1 FROM q.owner_docs d
    WHERE d.pr_number IS NOT NULL
      AND (d.id = e.target_id
        OR (instr(e.target_id, '/') > 0
          AND d.path = substr(e.target_id, instr(e.target_id, '/') + 1)
          AND (d.repo = substr(e.target_id, 1, instr(e.target_id, '/') - 1)
            OR d.repo LIKE '%/' || substr(e.target_id, 1, instr(e.target_id, '/') - 1))))
  )
  AND e.at_ms >= :from_ms
  AND e.at_ms < :until_ms
