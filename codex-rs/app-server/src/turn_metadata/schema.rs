//! Facts are ordered by original item ordinal and index within that item.

pub(super) const SCHEMA: &str = "
DROP TABLE IF EXISTS facts;
DROP TABLE IF EXISTS turns;
CREATE TABLE turns (
    id INTEGER PRIMARY KEY,
    rollout TEXT NOT NULL, turn_id TEXT NOT NULL,
    position INTEGER NOT NULL, final_agent_ordinal INTEGER,
    UNIQUE(rollout,turn_id)
);
CREATE INDEX private_turns ON turns(rollout) WHERE position<0;
CREATE TABLE facts (
    turn INTEGER NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL, fact_index INTEGER NOT NULL, item_id TEXT,
    payload BLOB,
    PRIMARY KEY(turn,ordinal,fact_index)
);
CREATE INDEX unsupported ON facts(turn) WHERE payload IS NULL;
";
