-- Features declared as data (api/features.rs). `store` is the table or stream it keeps its things in, whose
-- grants decide who may use the feature. Times are unix seconds.
CREATE TABLE IF NOT EXISTS _amux_features (
    id         TEXT PRIMARY KEY,
    app        TEXT NOT NULL,
    name       TEXT NOT NULL,
    version    INTEGER NOT NULL,
    body       TEXT NOT NULL,
    store      TEXT NOT NULL,
    changed_by TEXT NOT NULL,
    changed_at INTEGER NOT NULL
);
-- Every declaration a feature has had, and who gave it.
CREATE TABLE IF NOT EXISTS _amux_feature_versions (
    feature    TEXT NOT NULL,
    version    INTEGER NOT NULL,
    body       TEXT NOT NULL,
    changed_by TEXT NOT NULL,
    trace      TEXT,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (feature, version)
);
CREATE UNIQUE INDEX IF NOT EXISTS _amux_features_name ON _amux_features (app, name);
