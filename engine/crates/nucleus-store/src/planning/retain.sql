WITH copies AS MATERIALIZED (
    SELECT sequence, action, at_ms,
           CASE WHEN action IN ('legacy_snapshot','legacy_version','project_import','import')
                THEN coalesce(unixepoch(json_extract(snapshot,'$.updatedAt'),'subsec'),
                       CASE WHEN action IN ('legacy_snapshot','legacy_version')
                            THEN unixepoch(json_extract(snapshot,'$.createdAt'),'subsec') END)
           END AS original_seconds,
           row_number() OVER (PARTITION BY snapshot COLLATE BINARY ORDER BY sequence) AS copy
    FROM planning_history WHERE project=?1 AND kind=?2 AND id=?3 AND sequence<=?4
), versions AS (
    SELECT sequence, action, coalesce(round(original_seconds*1000), at_ms) AS version_ms,
           row_number() OVER (ORDER BY sequence DESC) AS recency
    FROM copies WHERE copy=1
), first_native AS (
    SELECT min(sequence) AS seq
    FROM planning_history
    WHERE project=?1 AND kind='item' AND id=?3
      AND action NOT IN ('legacy_snapshot','legacy_version','project_import','import')
), pre_native_imports AS (
    SELECT sequence, version_ms,
           row_number() OVER (ORDER BY sequence DESC) AS import_recency
    FROM versions
    WHERE ?2='item'
      AND action IN ('legacy_snapshot','legacy_version','project_import','import')
      AND ((SELECT seq FROM first_native) IS NULL OR sequence < (SELECT seq FROM first_native))
), finished_item AS (
    SELECT 1 AS ok
    WHERE ?2='item'
      AND EXISTS (
          SELECT 1 FROM planning_items pi
          WHERE pi.project=?1 AND pi.id=?3
            AND (
                json_extract(pi.snapshot, '$.state')='dropped'
                OR (
                    json_extract(pi.snapshot, '$.state')='promoted'
                    AND NOT EXISTS (
                        SELECT 1 FROM tasks t
                        WHERE t.id=json_extract(pi.snapshot, '$.taskId')
                          AND t.phase NOT IN ('done','cancelled')
                    )
                )
            )
      )
      AND NOT EXISTS (
          SELECT 1 FROM planning_history newer
          WHERE newer.project=?1 AND newer.kind='item' AND newer.id=?3
            AND newer.sequence>?4
      )
      AND coalesce((SELECT max(coalesce(round(original_seconds*1000), at_ms)) FROM copies), ?5) < ?5
)
DELETE FROM planning_history WHERE sequence IN (
    SELECT sequence FROM copies WHERE copy>1
    UNION ALL
    SELECT sequence FROM versions WHERE recency>20 AND version_ms<?5
    UNION ALL
    SELECT sequence FROM versions WHERE recency>1 AND EXISTS (SELECT 1 FROM finished_item)
    UNION ALL
    SELECT sequence FROM pre_native_imports WHERE import_recency>1 AND version_ms<?5
)
AND (?2!='lane' OR NOT EXISTS (
    SELECT 1 FROM tasks WHERE json_extract(report_task,'$.project')=?1 AND (
        (json_extract(report_task,'$.lane')=?3
         AND json_extract(report_task,'$.delivery.artifact.version')=json_extract(planning_history.snapshot,'$.version'))
        OR (phase NOT IN ('done','cancelled') AND EXISTS (
            SELECT 1 FROM json_each(coalesce(json_extract(report_task,'$.baselines'), '[]')) b
            WHERE json_extract(b.value,'$.key')=?3
              AND json_extract(b.value,'$.version')=json_extract(planning_history.snapshot,'$.version')
        ))
    )
    AND sequence IN (SELECT sequence FROM versions)
))

-- Keep the latest saved occurrence of each lane even after old plan versions expire.
AND (?2!='plan' OR NOT EXISTS (
    SELECT 1 FROM json_each(coalesce(json_extract(planning_history.snapshot, '$.lanes'), json_extract(planning_history.snapshot, '$.entries'))) entry
    WHERE NOT EXISTS (
        SELECT 1 FROM planning_history newer, json_each(coalesce(json_extract(newer.snapshot, '$.lanes'), json_extract(newer.snapshot, '$.entries'))) newer_entry
        WHERE newer.project=?1 AND newer.kind='plan' AND newer.id=?3
          AND (CAST(json_extract(newer.snapshot, '$.version') AS INTEGER)>CAST(json_extract(planning_history.snapshot, '$.version') AS INTEGER)
            OR (json_extract(newer.snapshot, '$.version')=json_extract(planning_history.snapshot, '$.version') AND newer.sequence>planning_history.sequence))
          AND coalesce(json_extract(newer_entry.value, '$.key'), json_extract(newer_entry.value, '$.lane'))=coalesce(json_extract(entry.value, '$.key'), json_extract(entry.value, '$.lane'))
    )
))
AND (?2!='lane' OR action!='status' OR EXISTS (
    SELECT 1 FROM planning_history newer WHERE newer.project=?1 AND newer.kind='lane'
      AND newer.id=?3 AND newer.action='status' AND newer.sequence>planning_history.sequence
));
