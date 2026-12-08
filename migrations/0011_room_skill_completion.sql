BEGIN;

ALTER TABLE room_skill_tasks
    ADD COLUMN parent_task_id UUID UNIQUE REFERENCES room_skill_tasks(task_id),
    ADD COLUMN delegation_request_id UUID,
    ADD COLUMN source_event_id UUID REFERENCES room_events(event_id),
    ADD CONSTRAINT room_skill_task_link_complete
        CHECK (num_nonnulls(parent_task_id, delegation_request_id, source_event_id) IN (0, 3));

CREATE TABLE room_skill_completions (
    task_id UUID PRIMARY KEY REFERENCES room_skill_tasks(task_id),
    update_id UUID NOT NULL,
    context_digest TEXT NOT NULL,
    fingerprint BYTEA NOT NULL,
    delegation_fingerprint BYTEA,
    receipt JSONB NOT NULL
);

COMMIT;
