# Changelog

## v1.1.0

This release stores doctors' reports beside your lab results, adds dated plan steps and lets you hold your weight in a range once the loss phase is over. The MCP server now has 49 tools.

- Medical records: save consultations, imaging, prescriptions and discharge summaries with their scans or PDFs. They appear on the timeline and in the digest, doctor report and full backup. MCP clients use `get_medical_records` and `save_medical_record`.
- Plan steps: record what to do and when, and which step it follows. Today lists the steps, and the Telegram bot reminds you on the day. Steps about GLP-1, HRT or supplements are announced without their text. The MCP tools are `get_plan_steps` and `save_plan_step`.
- Weight corridor: switch from losing to holding in Settings and set two bounds. Today shows your weekly average and tells you when it leaves the range. Goals to lose more weight and the plateau alert pause.
- Reworked screens: Today has a single to-do list and 14-day metric strips. Recovery charts sleep scores, Labs has a table view and an archive, and Genetics has search. Workouts shows Hevy sessions and Garmin activities together.

Fixes:

- Full backups and LLM exports no longer load the whole history into memory, which could push the container past its limit.
- MCP clients stay connected after 30 idle minutes or a server restart. The server used to answer 404 to their next request.
- `get_garmin_metrics` returns the whole day of intraday samples. It used to stop at 1,000 points, so the night filled the response and the daytime was missing.
- Daily screens and MCP tools agree on when your day starts.
- The plateau alert needs at least four weigh-ins over two weeks. Three readings after a dose change used to trigger it.
- Body fat comes from one source, with BIA scans as the default. Lab results with different spellings of one test are merged.
- The app shows a banner when its data is stale, and a weight entry fails quickly if the server is unreachable.

**Upgrading from 1.0.0:** [verify a backup](https://github.com/ilodezis/vitals/blob/v1.1.0/docs/SQLITE.md#daily-snapshots-and-recovery), then replace `compose.yaml` with the one attached here. Keep your `.env` and storage directories and run `docker compose up -d --wait`. The server adds the new tables when it starts.

## v1.0.0

Vitals brings Garmin sleep, Hevy workouts, weight, meals and lab results into a single timeline. The Rust server runs the dashboard, scheduler and 45 MCP tools in one container. It stores health records and short-lived runtime data in separate SQLite files.

- Install on Linux AMD64 or ARM64 with the attached `compose.yaml` and `env.example`. The [setup guide](https://github.com/ilodezis/vitals/blob/v1.0.0/README.md#install) covers credentials and storage permissions.
- The built-in Garmin client keeps existing session files. Jiff handles local dates and daylight saving transitions. The server reads the bundled YAML catalogs with serde-saphyr.
- Daily snapshots include the main database, uploaded files and Garmin session. Keep a separate copy of `.env`.
- The image is signed with Cosign. Each architecture has an SPDX inventory. The release includes checksums for the downloads.

**Upgrading from PostgreSQL?** Read the [migration guide](https://github.com/ilodezis/vitals/blob/v1.0.0/docs/SQLITE.md) before switching containers. The [Python branch](https://github.com/ilodezis/vitals/tree/legacy/python-postgres-redis) retains the earlier code and changelog. The former Python tag is now `legacy/v1.0.0`. Use a fresh checkout for this release.
