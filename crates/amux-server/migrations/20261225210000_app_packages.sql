-- Packages for an App's checks and build, off unless the link asks (api/app_packages.rs).
ALTER TABLE app_repos ADD COLUMN install TEXT NOT NULL DEFAULT '';    -- '' or npm
ALTER TABLE app_releases ADD COLUMN install TEXT NOT NULL DEFAULT '';
ALTER TABLE app_lands ADD COLUMN install TEXT NOT NULL DEFAULT '';
