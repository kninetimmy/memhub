-- Imports can reuse a pending ID at the same checkout. Keep a receipt for
-- each distinct proposal, including earlier ones a restore may bring back.
-- The empty fingerprint denotes a pre-0029 receipt: its original proposal
-- cannot be reconstructed from a potentially overwritten global fact.
CREATE TABLE global_accept_markers_0029 (
    repo_key        TEXT    NOT NULL,
    pending_id      INTEGER NOT NULL,
    durable_table   TEXT    NOT NULL,
    durable_id      INTEGER NOT NULL,
    created_at      TEXT    NOT NULL DEFAULT CURRENT_TIMESTAMP,
    proposal_sha256 TEXT    NOT NULL DEFAULT ''
        CHECK (proposal_sha256 = '' OR
               (length(proposal_sha256) = 64 AND proposal_sha256 NOT GLOB '*[^0-9a-f]*')),
    PRIMARY KEY (repo_key, pending_id, proposal_sha256)
);

-- Require exactly the five columns of 0016. Don't silently discard an
-- existing fingerprint if the migration ledger is missing an entry.
INSERT INTO global_accept_markers_0029
    (repo_key, pending_id, durable_table, durable_id, created_at)
SELECT * FROM global_accept_markers;

DROP TABLE global_accept_markers;
ALTER TABLE global_accept_markers_0029 RENAME TO global_accept_markers;
