BEGIN;

CREATE TABLE room_skill_tasks (
    task_id UUID PRIMARY KEY,
    room_id UUID NOT NULL,
    request_id UUID NOT NULL,
    requested_event_id UUID NOT NULL REFERENCES room_events(event_id),
    requester_id UUID NOT NULL,
    agent_id UUID NOT NULL,
    skill_id TEXT NOT NULL,
    input BYTEA NOT NULL,
    context_revision BIGINT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'succeeded', 'failed')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (room_id, request_id)
);

COMMIT;
