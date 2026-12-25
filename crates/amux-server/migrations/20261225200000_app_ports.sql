-- Apps on a port, released beside the version they replace (api/app_run.rs).
ALTER TABLE app_repos ADD COLUMN kind TEXT NOT NULL DEFAULT 'page';      -- page, or port
ALTER TABLE app_repos ADD COLUMN start TEXT NOT NULL DEFAULT '';         -- port: the command that serves $PORT
ALTER TABLE app_releases ADD COLUMN kind TEXT NOT NULL DEFAULT 'page';
ALTER TABLE app_releases ADD COLUMN start TEXT NOT NULL DEFAULT '';
ALTER TABLE app_releases ADD COLUMN port INTEGER NOT NULL DEFAULT 0;          -- port: where this version listens
ALTER TABLE app_releases ADD COLUMN previous_port INTEGER NOT NULL DEFAULT 0; -- port: written before the switch
