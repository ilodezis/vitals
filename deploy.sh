#!/bin/bash
# Vitals deploy script. Runs on the server, from the checkout it lives in.
set -euo pipefail

# The whole body is a function so bash parses the file up front. Without this,
# the `git reset --hard` below can rewrite this very script mid-execution and
# bash resumes reading at a stale byte offset — garbage, on the one deploy that
# actually changes deploy.sh.
main() {
  cd "$(dirname "$0")"

  # Deploy whatever branch the checkout is standing on, not a name baked into
  # this file. A literal here is a trap with no warning attached: point the
  # server at a branch to try something, and the next deploy silently drags it
  # back, leaving a server that reports success and serves the old code.
  branch="$(git rev-parse --abbrev-ref HEAD)"
  if [ "$branch" = "HEAD" ]; then
    echo "Detached HEAD — 'git checkout <branch>' before deploying." >&2
    exit 1
  fi

  # GitHub is the source of truth — hard-sync so the deploy target always
  # matches origin, discarding any local drift.
  git fetch origin
  if ! git rev-parse --verify --quiet "origin/$branch" >/dev/null; then
    echo "origin/$branch does not exist — push the branch first." >&2
    exit 1
  fi
  before="$(git rev-parse HEAD)"
  git reset --hard "origin/$branch"

  if ! grep -q '^VITALS_DATABASE_URL=sqlite:' .env; then
    echo "Migrate the PostgreSQL installation before switching Compose." >&2
    exit 1
  fi
  mkdir -p data/db backups/sqlite
  chmod 700 data/db backups/sqlite
  docker compose up -d --build

  # Wait at least as long as compose's start_period (120s) so a slow first
  # start/migration is not rolled back mid-boot. /health returns 503 when the
  # database, Redis, scheduler OR the backup marker is unhealthy; a stale/failed
  # backup marker must not roll back otherwise healthy code (it would build a
  # deploy loop). Treat the app as live on HTTP 200, or on a 503 whose JSON
  # still reports database+redis+scheduler all "ok". Real DB/Redis/scheduler
  # failures never satisfy that check and still trigger rollback below.
  health_timeout="${VITALS_DEPLOY_HEALTH_TIMEOUT_SECONDS:-240}"
  echo "→ waiting up to ${health_timeout}s for Vitals health check..."
  healthy=0
  last_health="(no response)"
  health_body="$(mktemp)"
  for _ in $(seq 1 "$health_timeout"); do
    : > "$health_body"
    code="$(curl -sS -m 5 -o "$health_body" -w '%{http_code}' http://127.0.0.1:8000/health 2>/dev/null || true)"
    code="${code:-000}"
    if [ "$code" = "200" ]; then
      healthy=1
      break
    fi
    if [ "$code" != "000" ] \
      && grep -qE '"database"[[:space:]]*:[[:space:]]*"ok"' "$health_body" 2>/dev/null \
      && grep -qE '"redis"[[:space:]]*:[[:space:]]*"ok"' "$health_body" 2>/dev/null \
      && grep -qE '"scheduler"[[:space:]]*:[[:space:]]*"ok"' "$health_body" 2>/dev/null; then
      echo "→ Vitals core subsystems are healthy (HTTP ${code}; backup is degraded — not rolling back code)"
      healthy=1
      break
    fi
    if [ "$code" = "000" ]; then
      last_health="connection failed"
    else
      last_health="HTTP $code: $(tr -d '\n' < "$health_body" | cut -c1-300)"
    fi
    sleep 1
  done
  rm -f "$health_body"

  if [ "$healthy" -ne 1 ]; then
    echo "ROLLBACK: Vitals unhealthy after ${health_timeout}s ($last_health) — rolling back to $before" >&2
    if ! git show "$before:docker-compose.yml" | grep -q "VITALS_EMBEDDED_BACKUP"; then echo "Refusing automatic rollback across storage engines" >&2; exit 1; fi
    git reset --hard "$before"
    docker compose up -d --build

    echo "ROLLBACK COMPLETE: restored $before" >&2
    exit 1
  fi

  # Name the branch on the way out: "it deployed but nothing changed" is almost
  # always this line disagreeing with what you assumed was checked out.
  echo "✓ Vitals deployed — $branch @ $(git rev-parse --short HEAD)"
}

main "$@"
