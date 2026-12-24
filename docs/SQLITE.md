# SQLite storage

The Compose service runs one application instance on a local disk. The main database lives in `data/db/vitals.db`. A separate `runtime.db` holds locks, quotas, short-lived credentials and session state so that a lock can be released while a transaction is open in the main database. The legacy configuration key `VITALS_REDIS_URL` accepts the second SQLite URL. Keep both directories private. Mount directories so that SQLite can create its WAL and shared memory files.

## Moving an existing installation

Check the source before starting. The importer expects the Alembic stamp `0041` and exactly one entry in `rust_migrations`, `0042_raw_payloads_unique_external_id`. On a Python-only installation, the second table is absent. Keep the original database intact and prepare a dedicated **restored copy** of the final [Python database](https://github.com/ilodezis/vitals/tree/legacy/python-postgres-redis) at Alembic `0041`. On that copy only, apply the PostgreSQL portion of [revision 0042](../rust/vitals-core/src/migrate.rs) in one transaction with psql.

```sql
\set ON_ERROR_STOP on
BEGIN;
CREATE UNIQUE INDEX IF NOT EXISTS uq_raw_payloads_domain_source_external
    ON raw_payloads (domain, source, external_id) WHERE external_id IS NOT NULL;
CREATE TABLE rust_migrations (version text PRIMARY KEY, applied_at timestamp NOT NULL);
INSERT INTO rust_migrations VALUES ('0042_raw_payloads_unique_external_id', CURRENT_TIMESTAMP);
COMMIT;
```

If the index fails, stop and investigate duplicate IDs on the copy. Never discard rows to force an import. Recreate this copy from a fresh dump after stopping writes for the final cutover. Point the import container's `VITALS_DATABASE_URL` at the prepared copy. Skip this preparation for a source already at revision 0042.

Use the old Compose file until the import finishes. Save the old image, Compose file, environment, volumes and a fresh PostgreSQL dump. Test the dump in an isolated database. Keep the same signing secrets, origin, timezone, upload directory and Garmin session volume.

Use the release image `ghcr.io/ilodezis/vitals:1.0.0` or build it separately. Run the CLI inside that image on the old Compose network with the old environment file mounted at `/app/.env` and an empty private destination directory mounted at `/data/db`. The directory must be writable by the application UID. The source must be the dedicated Vitals database at revision 0042, with the standard public schema.

1. Rehearse with `vitals import-postgres /data/db/trial.db`. The importer takes a read-only repeatable snapshot, checks the table and column inventory, compares typed row digests in primary-key order and checks integrity and references. It refuses to replace any file. A failed attempt can leave a private `.partial` file. Use another name for subsequent attempts.
2. Run `vitals migrate` with `VITALS_DATABASE_URL=sqlite:///data/db/trial.db?mode=rw`. Verify the trial with `vitals verify /data/db/trial.db`. Use an isolated copy for application tests with outbound traffic disabled.
3. If a station is configured, start `vitals buffer-station sqlite:///data/db/journal.db?mode=rwc` in a separate container before stopping the old application. Check for inserted samples.
4. Stop the old application and backup worker. Keep PostgreSQL and Redis running. Repeat the import to `/data/db/vitals.db`. Run `vitals import-runtime sqlite:///data/db/runtime.db?mode=rwc` against the dedicated Redis instance. It must contain only Vitals keys.
5. Change the main and runtime URLs to the two SQLite paths in the example environment. Set the main database to `mode=rw` to fail closed if it goes missing. Run migrations and repeat verification. For the station, run `vitals replay-station /data/db/vitals.db /data/db/journal.db` before startup and once more after the first successful live poll and stopping the buffer. Replay uses the station, boot and sequence number to avoid duplicates.
6. Start the new Compose service with `VITALS_ARCHIVE_SAMPLES=0` until you have checked login, history, integrations and the first backup. Check `/health`. Its legacy `redis` field reports the embedded runtime store. Keep the old databases stopped and retain their volumes.

Before reopening writes, a failed cutover can revert to the saved PostgreSQL stack. After reopening writes, use a known-good SQLite-compatible image with the current files. The frozen PostgreSQL volume does not contain later updates. Never point an older reader at compacted history unless it supports archive blocks.

## Daily snapshots and recovery

The application checks hourly for a daily snapshot. The script uses the SQLite online backup API and verifies the result before bundling it with uploads and Garmin files. The runtime store and environment file are excluded. Save the environment file separately in secure storage. Restoring without runtime state resets rate limits and invalidates pending login challenges. Keep the backup directory on a private mount. Set `VITALS_BACKUP_AGE_RECIPIENT` to encrypt the archive with age. For a second copy, mount another disk and set `VITALS_BACKUP_OFFSITE_DIR` to that mount in the container.

Extract a trusted backup into an empty private directory. For encrypted files, decrypt with `age -d` before decompressing. The following example verifies a plain backup using the release image.

```sh
umask 077
mkdir recovery
zstd -dc "$BACKUP" | tar -xf - -C recovery
docker run --rm --network none -v "$PWD/recovery:/recovery" ghcr.io/ilodezis/vitals:1.0.0 vitals verify /recovery/vitals.db
```

Stop the app, preserve the entire previous database directory including WAL files and keep a copy of both file mounts. Install the verified database in a fresh directory, restore uploads and Garmin files to their mounts, and make them accessible to the application UID. Use `mode=rwc` for the new runtime store. Start the application and check history and `/health` before accepting writes.

## Station history

With `VITALS_ARCHIVE_SAMPLES=1`, after a successful backup check Vitals compresses complete station days older than 30 days inside the database. Each block contains all original fields. The worker verifies decompression and row equality before replacing rows in a single transaction. Historical queries read both representations. SQLite can reuse the freed pages. The database file may stay the same size until it is compacted.
