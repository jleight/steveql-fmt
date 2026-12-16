-- name: ListenProjectLog :exec
-- Wakes this connection when a change is logged.
LISTEN project_log;

-- name: NotifyProjectLog :exec
NOTIFY project_log, '1';

-- name: Unlisten :exec
UNLISTEN *;
