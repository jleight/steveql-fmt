-- name: ListPeers :many
SELECT  p.*
FROM    peers   p
ORDER BY p.host;

-- name: UnfetchedAttachments :many
SELECT   a.*
        ,p.home_peer_id
FROM        attachments a
INNER JOIN  projects    p   ON  p.id = a.project_id
WHERE   a.fetched_at IS NULL;
