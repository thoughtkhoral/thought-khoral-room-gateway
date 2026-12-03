BEGIN;

CREATE TABLE room_text_turns (
    task_id UUID PRIMARY KEY,
    room_id UUID NOT NULL,
    request_id UUID NOT NULL,
    requester_id UUID NOT NULL,
    trigger_event_id UUID NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    frozen_input JSONB NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('reserved', 'running', 'completed', 'failed', 'expired')),
    lease_token UUID,
    result JSONB,
    reply_event_id UUID,
    UNIQUE (room_id, request_id),
    FOREIGN KEY (room_id, request_id) REFERENCES room_requests (room_id, request_id),
    FOREIGN KEY (trigger_event_id, room_id) REFERENCES room_events (event_id, room_id),
    FOREIGN KEY (reply_event_id, room_id) REFERENCES room_events (event_id, room_id),
    CHECK ((state = 'completed') = (reply_event_id IS NOT NULL)),
    CHECK ((state IN ('completed', 'failed')) = (result IS NOT NULL))
);

CREATE UNIQUE INDEX room_text_turns_active_room
    ON room_text_turns (room_id) WHERE state IN ('reserved', 'running');

COMMIT;
