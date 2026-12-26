-- The ledger's event log from when its `kind` was a CHECK constraint.
PRAGMA legacy_alter_table = ON;
PRAGMA ignore_check_constraints = ON;
CREATE TABLE approval_events_old (
    request_id     TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    kind           TEXT    NOT NULL CHECK (kind IN ('claimed', 'decided', 'expired', 'abandoned', 'late_decision')),
    actor          BLOB,
    decided_option TEXT,
    remember_scope TEXT,
    auto_reason    TEXT,
    note           TEXT,
    created_at     INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    -- An `escalated` event's reviewer before and after; NULL on every
    -- other kind.
    from_reviewer  BLOB,
    to_reviewer    BLOB,
    PRIMARY KEY (request_id, seq)
);
INSERT INTO approval_events_old SELECT * FROM approval_events;
DROP TABLE approval_events;
ALTER TABLE approval_events_old RENAME TO approval_events;
PRAGMA ignore_check_constraints = OFF;
PRAGMA legacy_alter_table = OFF;
