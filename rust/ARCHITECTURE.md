# Vitals architecture

Read this before adding code. The Rust workspace lives in `rust/`. Vitals was ported from
Python; paths such as `vitals/...` or `web/api/...` in comments and in `research/` name the
original files, which are no longer in this repository.

## Workspace crates

| Crate | Responsibility |
|---|---|
| `vitals-core` | config, enums, timeutils, runtime overlay, i18n dicts, embedded YAML/JSON assets, dynamic DB layer + schema/migrate, errors, alerts/raw_payload/conflict engine/catalog/registrations, pure analytics (rolling, regression, navy, progression, body_metrics) |
| `vitals-runtime` | `AppState`, RedisHandle (SQLite runtime store, Redis and in-memory), scheduler reload hook |
| `vitals-settings` | modules_service, language_service, profile_store, proactive prefs |
| `vitals-media` | photo_derivatives (WebP copies, backfill) |
| `vitals-integrations` | built-in Garmin Connect client, hevy client, openrouter LLM/vision, telegram sender, esphome station client |
| `vitals-security` | itsdangerous-compatible serializers, bcrypt passwords, TOTP 2FA, passkey/WebAuthn service, twofa_service |
| `vitals-weight` | weight_service, body_scan_service |
| `vitals-therapy` | glp1_service, hrt_service, hrt_cycle_service, hrt_template_service, hrt_catalog, hrt_reminders |
| `vitals-labs` | labs_service, genetics_service, genetics_vcf |
| `vitals-care` | supplements_service, skincare_service |
| `vitals-garmin` | garmin_service, garmin_weight_service + jobs |
| `vitals-fitness` | hevy_service, nutrition_service |
| `vitals-notify` | proactive channels (Notifier), delivery/budget/quiet hours, compose, narrative_guard |
| `vitals-environment` | environment/* services + environment_context |
| `vitals-signals` | signals_service, timeline_service |
| `vitals-proactive` | proactive brief/plan/inbound/nudges/skincare + digest_service |
| `vitals-platform` | today, milestones, charts/chart_data/custom_charts, share/share_chart, reports, data_portability, nav_status, conflict_service, raw photo helpers |
| `vitals-scheduler` | scheduler framework, runtime locks/heartbeats, job registry, job wiring |
| `vitals-mcp` | MCP JSON-RPC/streamable HTTP server at `/mcp/`, OAuth-protected access, the consolidated 45-tool surface + 2 resources + 1 prompt (generated manifest in `src/assets/tools.json`) |
| `vitals-web` | axum app: auth pages (bcrypt/TOTP/passkeys), OAuth authorize/token, middleware (CSRF/CSP/gzip/cache), `/api/v1/*` (144 routes), SPA shell, static/uploads, health, external API, telegram webhook, public share report, templates |
| `vitals-app` | binary `vitals`: CLI subcommands (serve, migration, snapshot, verification and import), startup seeding, wiring everything |

## DB conventions (important)

* Everything uses `vitals_core::db::{Db, Conn, SqlVal, DbRowHelpers}` — dynamic sqlx
  wrapper working on PostgreSQL AND SQLite. Schema DDL lives in
  `vitals-core/migrations/schema_{sqlite,postgres}.sql` (Alembic head `0041` stamped
  in `alembic_version`; fresh DB gets the exact metadata schema + seed rows).
* Service functions are `pub async fn ...(conn: &mut Conn, ...) -> CoreResult<T>`
  (callers own commit/transaction; no global session). For pure functions, plain Rust.
* SQL: write `?` placeholders; `Conn` translates to `$n` for Postgres. Use
  `vitals_core::params![...]` / `vec![...into()]`. Bind JSON as `SqlVal::Json` or
  `Option<Value>` (maps to JSONB in Postgres, TEXT in SQLite). Read JSON columns
  with `row.json("col")` / `row.opt_json("col")` (works for both backends).
* Dates are stored as NaiveDate; datetimes as local naive NaiveDateTime (Python
  `timeutils.now_local()` semantics). Parse row values via `row.date("col")`,
  `row.datetime("col")`. Format API timestamps with
  `timeutils::format_iso(dt, is_utc, to_local)`.
* Booleans: SQLite stores 0/1; `row.opt_bool("col")` handles both. Bind `bool` as SqlVal.
* SQLite JSON columns are declared TEXT in the embedded schema; never rely on
  SQLite JSON functions or `->>` in portable SQL — read/parse JSON in Rust.
* No `unwrap()`/`expect()`/`panic!()` in service code on recoverable paths; return
  `CoreError` (`NotFound`, `Validation`, `ModuleDisabled`, `ConflictBlocked`, `Db`,
  `Internal`, `Unauthorized`, `Forbidden`). `ConflictBlocked` carries
  `Vec<conflict_engine::Violation>` and maps to HTTP 409 / MCP `{blocked:true,...}`.
* Use `jiff` for dates. Business "now/today" must come from `vitals_core::timeutils`.
* Data assets (YAML/JSON) are embedded from `vitals-core/src/assets/` via
  `include_str!("../../vitals-core/src/assets/<file>")` (path relative to a source
  file in `rust/vitals-<crate>/src/`). i18n: use `vitals_core::i18n::t` / `tr!`.
* HTTP responses: JSON keys/status codes must match `frontend/src/api/openapi.json`
  (datetimes ISO with offset via format_iso, `{detail: ...}` for plain errors,
  `{error: ...}` for `/api` errors).
* Tests: SQLite in-memory via `Db::connect_memory().await` + `migrate(&db)`
  (or `ensure_schema`). Each test gets its own DB. Use `#[tokio::test]`.
  Warnings-as-errors clippy: no dead code, no unused imports, no warnings.
