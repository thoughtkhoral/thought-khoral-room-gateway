BEGIN;

ALTER TABLE room_skill_tasks
    ADD COLUMN lease_token UUID,
    ADD COLUMN lease_expires_at TIMESTAMPTZ,
    ADD CONSTRAINT room_skill_lease_complete
        CHECK ((lease_token IS NULL) = (lease_expires_at IS NULL));

CREATE INDEX room_skill_tasks_claim_idx
    ON room_skill_tasks (agent_id, created_at, task_id)
    WHERE state IN ('queued', 'running');

COMMIT;
