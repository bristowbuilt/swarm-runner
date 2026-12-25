-- Claims precede runtime creation and survive runtime cleanup.
CREATE TABLE execution_claims (
    claim_key TEXT NOT NULL PRIMARY KEY CHECK(length(claim_key)>0),
    run_id TEXT NOT NULL UNIQUE CHECK(length(run_id)>0),
    binding_json TEXT NOT NULL CHECK(json_valid(binding_json)),
    policy_json TEXT NOT NULL CHECK(json_valid(policy_json)),
    state_json TEXT NOT NULL CHECK(json_valid(state_json))
) STRICT;

-- Keep released rows so a resource's generation never resets.
CREATE TABLE execution_reservations (
    resource TEXT NOT NULL PRIMARY KEY CHECK(length(resource)>0),
    run_id TEXT REFERENCES execution_claims(run_id),
    fence INTEGER NOT NULL CHECK(fence>0),
    expires_at INTEGER NOT NULL
) STRICT;

CREATE TABLE execution_events (
    run_id TEXT NOT NULL REFERENCES execution_claims(run_id),
    seq INTEGER NOT NULL CHECK(seq>0),
    event_json TEXT NOT NULL CHECK(json_valid(event_json)),
    PRIMARY KEY(run_id, seq)
) STRICT;
UPDATE execution_schema SET version=1 WHERE singleton=1;
