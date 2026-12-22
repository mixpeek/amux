-- Voice snippets: a trigger phrase expands to stored text during dictation
-- (Athena-style). The trigger is unique and case-insensitive (the dictation
-- engine normalises to lowercase before matching).
CREATE TABLE IF NOT EXISTS dictation_snippets (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    trigger TEXT    NOT NULL COLLATE NOCASE,
    text    TEXT    NOT NULL DEFAULT '',
    created INTEGER NOT NULL DEFAULT 0,
    UNIQUE(trigger)
);
