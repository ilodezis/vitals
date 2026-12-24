# Contributing to Vitals

Bug reports, documentation improvements and pull requests are welcome.

Vitals is a Rust workspace in `rust/` and a React app in `frontend/`. Server-rendered pages and static files are in `web/`.

## How to Report a Bug

1. Search [existing issues](https://github.com/ilodezis/vitals/issues) first — it may already be reported.
2. Open a new issue using the **Bug Report** template.
3. Include: `rustc --version` / `cargo --version`, `node --version`, Docker version, OS, the exact steps to reproduce, and what you expected vs. what happened.

> [!CAUTION]
> **Never include real health data, API keys, or passwords in bug reports.** Sanitize all examples.

## How to Request a Feature

Open an issue using the **Feature Request** template. Describe the use case, not just the implementation idea.

## Pull Requests

1. **Fork** the repository and create a branch from the default branch (`git checkout -b fix/your-fix`).
2. **Write tests** — all PRs must include tests for the changed behavior. Run `cargo test --workspace` (from `rust/`) and `npm --prefix frontend run check` before submitting.
3. **One concern per PR** — keep changes focused. A PR that fixes a bug + adds a feature is harder to review.
4. **Follow the existing style** — run `cargo fmt --all` and `cargo clippy --workspace --all-targets -- -D warnings` from `rust/`; warnings are errors in CI. See [rust/ARCHITECTURE.md](rust/ARCHITECTURE.md) for crate boundaries and DB conventions.
5. Open the PR against the default branch with a clear description of *what* changed and *why*.

> [!NOTE]
> **Touching the interface?** It is a React app in `frontend/`. Run
> `npm --prefix frontend run check` (type check, vitest, build, size budget) before
> submitting; the build output in `web/static/app` is not committed. See
> [docs/DESIGN_SYSTEM.md](docs/DESIGN_SYSTEM.md).
>
> **Touching the API?** `frontend/src/api/openapi.json` and the generated
> `schema.d.ts` are part of the API contract; Rust tests check that the schema
> matches the endpoint inventory and that its stamp is current. Keep them in sync
> when endpoints change.
>
> **Bumping a dependency?** Rust dependencies are locked in `rust/Cargo.lock`
> (workspace deps in `rust/Cargo.toml`); commit `Cargo.lock` together with
> `Cargo.toml`. The Docker base images and GitHub Actions are pinned by digest/SHA
> — keep the pins and comments in `Dockerfile`, `docker-compose.yml`,
> `.github/workflows/ci.yml` and `scripts/test_postgres.sh` in sync.

## Development Setup

Use Rust 1.99.1, Node 26 and Poppler utilities. The app uses SQLite by default.

```bash
git clone https://github.com/ilodezis/vitals.git
cd vitals
cp .env.example .env
npm --prefix frontend ci
npm --prefix frontend run build   # React SPA -> web/static/app (not committed)
```

Set the credentials as described in the [installation guide](README.md#install).
For local HTTP development, use these values in `.env`.

```dotenv
VITALS_DATABASE_URL=sqlite://local_vitals.db?mode=rwc
VITALS_REDIS_URL=sqlite://local_runtime.db?mode=rwc
VITALS_COOKIE_SECURE=false
```

Start the app from the repository root. It applies migrations on startup.

```bash
cargo run --manifest-path rust/Cargo.toml -p vitals-app --bin vitals -- serve
```

`vitals migrate` applies migrations only and `vitals healthcheck --url http://127.0.0.1:8000/health`
checks readiness. The app loads `.env` from its working directory. For a full
production-like stack use `docker compose up -d --build` (see [storage and backups](docs/SQLITE.md)).

## Running Tests

```bash
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                 # SQLite unit/integration + HTTP/MCP contracts
cd ..

# PostgreSQL integration tests (requires Docker)
bash scripts/test_postgres.sh

# Frontend: types, vitest, build, bundle budget
npm --prefix frontend run check
```

Run `git config core.hooksPath .githooks` once per clone to enable the pre-push
hook: it runs `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace`, and (when `frontend/node_modules` exists)
`npm run check` inside `frontend/`. A red check blocks the push.

`scripts/test_postgres.sh` is a convenience wrapper: it starts a throwaway
`postgres:18-alpine` and runs
`cargo test -p vitals-core --test postgres_integration -- --include-ignored`.
If Docker isn't available, any local PostgreSQL 18 works — create an empty
database and run:

```bash
cd rust
VITALS_TEST_DATABASE_URL="postgresql://postgres:<pass>@127.0.0.1:5432/vitals_test" \
  cargo test -p vitals-core --test postgres_integration -- --include-ignored
```

Without the `postgres_integration` target invocation the PostgreSQL test stays
ignored — it covers the things SQLite only pretends to support (JSONB
containment, GIN, partial-unique indexes, timestamp/timezone behavior).

## Generated Frontend Files

- Text: edit `rust/vitals-core/src/assets/i18n.json`, then run `npm --prefix frontend run gen:i18n`.
- API types: edit `frontend/src/api/openapi.json` together with the Rust route, then run
  `npm --prefix frontend run gen:api`. A Rust test fails when the types are stale.

## Code of Conduct

Be respectful. This is a one-person project — patience is appreciated.


## Publishing a stable release

Update the workspace and frontend versions, both lockfiles and the matching `## vX.Y.Z` section in `CHANGELOG.md`. Run `bash scripts/test_release.sh`. A push to master runs the checks and publishes a signed multi-platform image tagged `sha-<full commit SHA>`. The release workflow uses the verified digest and SPDX files from that CI run. Push the matching version tag after CI passes, within the artifact retention period of 90 days. Use a new tag for each version. Scheduled checks and pull requests never publish images.
