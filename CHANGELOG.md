# Changelog

## v1.0.0

Vitals brings Garmin sleep, Hevy workouts, weight, meals and lab results into a single timeline. The Rust server runs the dashboard, scheduler and 45 MCP tools in one container. It stores health records and short-lived runtime data in separate SQLite files.

- Install on Linux AMD64 or ARM64 with the attached `compose.yaml` and `env.example`. The [setup guide](https://github.com/ilodezis/vitals/blob/v1.0.0/README.md#install) covers credentials and storage permissions.
- The built-in Garmin client keeps existing session files. Jiff handles local dates and daylight saving transitions. The server reads the bundled YAML catalogs with serde-saphyr.
- Daily snapshots include the main database, uploaded files and Garmin session. Keep a separate copy of `.env`.
- The image is signed with Cosign. Each architecture has an SPDX inventory. The release includes checksums for the downloads.

**Upgrading from PostgreSQL?** Read the [migration guide](https://github.com/ilodezis/vitals/blob/v1.0.0/docs/SQLITE.md) before switching containers. The [Python branch](https://github.com/ilodezis/vitals/tree/legacy/python-postgres-redis) retains the earlier code and changelog. The former Python tag is now `legacy/v1.0.0`. Use a fresh checkout for this release.
