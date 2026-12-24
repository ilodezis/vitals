#!/usr/bin/env bash
# Restore Vitals from backups produced by scripts/backup.sh.
#
# Usage:
#   bash scripts/restore.sh --db backups/vitals_YYYYMMDD_HHMMSS.sql.gz --force [--yes]
#   bash scripts/restore.sh --uploads backups/uploads_YYYYMMDD_HHMMSS.tar.gz [--force]
#   bash scripts/restore.sh --garmin backups/garmin_session_YYYYMMDD_HHMMSS.tar.gz [--force]
#   bash scripts/restore.sh --db ... --uploads ... --garmin ... --force --yes
#
# Safety:
#   * Validate archive integrity and the pg_dump trailer before any changes.
#   * A plan + warning is printed and confirmation ("yes") is required unless --yes.
#   * --db wipes and recreates the `public` schema, so it always requires --force.
#   * Existing non-empty uploads/garmin directories are never overwritten without
#     --force; .gitkeep is preserved.
#   * Stop vitals_app before restoring the database ("docker compose stop vitals_app")
#     and start it again afterwards so in-memory caches/connections see the new data.
#
# Database connection:
#   By default, if the compose `vitals_db` container is running, psql runs inside
#   it via `docker compose exec` (uses the container's POSTGRES_USER/POSTGRES_DB).
#   Otherwise a host `psql` is used with the standard PG* env vars. Override the
#   mode with VITALS_RESTORE_DB_MODE=docker|psql.
#
# Target directories:
#   uploads: --uploads-dir DIR (default $VITALS_UPLOADS_DIR or ./web/static/uploads)
#   garmin:  --garmin-dir DIR  (default $VITALS_GARMIN_SESSION_DIR or ./garmin_session;
#            for the compose named volume, restore into a host dir and copy it in,
#            or extract directly inside the container)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DB_FILE=""
UPLOADS_FILE=""
GARMIN_FILE=""
UPLOADS_DIR="${VITALS_RESTORE_UPLOADS_DIR:-${VITALS_UPLOADS_DIR:-$ROOT/web/static/uploads}}"
GARMIN_DIR="${VITALS_RESTORE_GARMIN_DIR:-${VITALS_GARMIN_SESSION_DIR:-$ROOT/garmin_session}}"
FORCE=0
ASSUME_YES=0

usage() {
    cat <<'EOF'
Restore Vitals from a backup created by scripts/backup.sh.

Options:
  --db FILE           Restore the database from a .sql.gz dump (requires --force)
  --uploads FILE      Restore uploads (lab PDFs/photos) from an uploads_*.tar.gz
  --garmin FILE       Restore the Garmin token store from garmin_session_*.tar.gz
  --uploads-dir DIR   Target directory for uploads (default: ./web/static/uploads)
  --garmin-dir DIR    Target directory for Garmin tokens (default: ./garmin_session)
  --force             Allow replacing the DB schema / non-empty target directories
  --yes, -y           Skip the interactive confirmation prompt (still prints warnings)
  -h, --help          Show this help

Environment:
  VITALS_RESTORE_DB_MODE   auto (default) | docker | psql
  PG*                      Used when restoring with host psql
  VITALS_RESTORE_UPLOADS_DIR / VITALS_RESTORE_GARMIN_DIR   Default target overrides
EOF
}

die() {
    echo "restore: $*" >&2
    exit 1
}

need_value() {
    [ "$#" -ge 2 ] || die "option $1 requires a value"
    [ -n "$2" ] || die "option $1 requires a non-empty value"
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --db)
            need_value "$@"
            DB_FILE="$2"
            shift 2
            ;;
        --uploads)
            need_value "$@"
            UPLOADS_FILE="$2"
            shift 2
            ;;
        --garmin)
            need_value "$@"
            GARMIN_FILE="$2"
            shift 2
            ;;
        --uploads-dir)
            need_value "$@"
            UPLOADS_DIR="$2"
            shift 2
            ;;
        --garmin-dir)
            need_value "$@"
            GARMIN_DIR="$2"
            shift 2
            ;;
        --force)
            FORCE=1
            shift
            ;;
        --yes | -y)
            ASSUME_YES=1
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            die "unknown argument: $1"
            ;;
    esac
done

if [ -z "$DB_FILE" ] && [ -z "$UPLOADS_FILE" ] && [ -z "$GARMIN_FILE" ]; then
    usage >&2
    die "nothing to restore: pass --db, --uploads and/or --garmin"
fi

check_file() {
    label="$1"
    file="$2"
    [ -f "$file" ] || die "$label file not found: $file"
    [ -r "$file" ] || die "$label file is not readable: $file"
}

if [ -n "$DB_FILE" ]; then
    check_file "database dump" "$DB_FILE"
    # Read the entire stream under pipefail. Valid gzip can still contain a
    # truncated dump that would leave an empty or partial schema after DROP.
    gzip -dc "$DB_FILE" | tail -n 5 | grep -Fx -- '-- PostgreSQL database dump complete' >/dev/null \
        || die "database dump is corrupt or missing the pg_dump completion trailer: $DB_FILE"
fi
if [ -n "$UPLOADS_FILE" ]; then
    check_file "uploads archive" "$UPLOADS_FILE"
    tar -tzf "$UPLOADS_FILE" >/dev/null 2>&1 || die "uploads archive is not a valid tar.gz: $UPLOADS_FILE"
fi
if [ -n "$GARMIN_FILE" ]; then
    check_file "Garmin archive" "$GARMIN_FILE"
    tar -tzf "$GARMIN_FILE" >/dev/null 2>&1 || die "Garmin archive is not a valid tar.gz: $GARMIN_FILE"
fi

dir_has_content() {
    [ -d "$1" ] && [ -n "$(ls -A "$1" 2>/dev/null | grep -v '^\.gitkeep$' || true)" ]
}

if [ -n "$DB_FILE" ] && [ "$FORCE" -ne 1 ]; then
    die "--db replaces the public schema of the target database; pass --force to confirm"
fi
if [ -n "$UPLOADS_FILE" ] && [ "$FORCE" -ne 1 ] && dir_has_content "$UPLOADS_DIR"; then
    die "uploads target directory is not empty: $UPLOADS_DIR (pass --force to overwrite)"
fi
if [ -n "$GARMIN_FILE" ] && [ "$FORCE" -ne 1 ] && dir_has_content "$GARMIN_DIR"; then
    die "Garmin target directory is not empty: $GARMIN_DIR (pass --force to overwrite)"
fi

use_docker_db=0
if [ -n "$DB_FILE" ]; then
    mode="${VITALS_RESTORE_DB_MODE:-auto}"
    case "$mode" in
        docker) use_docker_db=1 ;;
        psql) use_docker_db=0 ;;
        auto)
            if command -v docker >/dev/null 2>&1 \
                && [ -f "$ROOT/docker-compose.yml" ] \
                && (cd "$ROOT" && docker compose ps -q vitals_db 2>/dev/null | grep -q .); then
                use_docker_db=1
            fi
            ;;
        *) die "invalid VITALS_RESTORE_DB_MODE=$mode (use auto, docker or psql)" ;;
    esac
fi

echo "Restore plan:"
if [ -n "$DB_FILE" ]; then
    if [ "$use_docker_db" -eq 1 ]; then
        echo "  database : $DB_FILE -> DROP/CREATE public schema via docker compose exec vitals_db"
    else
        echo "  database : $DB_FILE -> DROP/CREATE public schema via psql (PGHOST=${PGHOST:-default})"
    fi
fi
if [ -n "$UPLOADS_FILE" ]; then
    echo "  uploads  : $UPLOADS_FILE -> $UPLOADS_DIR"
fi
if [ -n "$GARMIN_FILE" ]; then
    echo "  garmin   : $GARMIN_FILE -> $GARMIN_DIR"
fi
echo "WARNING: selected targets will be replaced. Stop vitals_app before restoring the database"
echo "         (docker compose stop vitals_app) and start it again afterwards."
if [ "$ASSUME_YES" -ne 1 ]; then
    printf "Type 'yes' to continue: "
    answer=""
    read -r answer || answer=""
    [ "$answer" = "yes" ] || die "aborted (type exactly 'yes' to confirm)"
fi

restore_db() {
    file="$1"
    prefix='DROP SCHEMA IF EXISTS public CASCADE;
CREATE SCHEMA public;'
    if [ "$use_docker_db" -eq 1 ]; then
        echo "→ restoring database via docker compose exec vitals_db…"
        {
            printf '%s\n' "$prefix"
            gzip -dc "$file"
        } | (cd "$ROOT" && docker compose exec -T vitals_db sh -c 'psql -X -v ON_ERROR_STOP=1 --single-transaction -U "$POSTGRES_USER" -d "$POSTGRES_DB" -f -')
    else
        command -v psql >/dev/null 2>&1 || die "psql not found and vitals_db container is not available; set VITALS_RESTORE_DB_MODE=docker or install a Postgres client"
        echo "→ restoring database via psql…"
        {
            printf '%s\n' "$prefix"
            gzip -dc "$file"
        } | psql -X -v ON_ERROR_STOP=1 --single-transaction -f -
    fi
    echo "✓ database restored from $file"
}

restore_tree() {
    label="$1"
    file="$2"
    target="$3"
    mkdir -p "$target"
    if dir_has_content "$target"; then
        if [ "$FORCE" -ne 1 ]; then
            die "$label target directory is not empty: $target (pass --force to overwrite)"
        fi
        echo "→ clearing existing $label contents in $target (--force)…"
        find "$target" -mindepth 1 ! -name '.gitkeep' -delete \
            || die "failed to clear $label target directory: $target"
    fi
    echo "→ extracting $label into $target…"
    tar -xzf "$file" -C "$target" || die "failed to extract $label archive into $target"
    echo "✓ $label restored into $target"
}

if [ -n "$DB_FILE" ]; then
    restore_db "$DB_FILE"
fi
if [ -n "$UPLOADS_FILE" ]; then
    restore_tree "uploads" "$UPLOADS_FILE" "$UPLOADS_DIR"
fi
if [ -n "$GARMIN_FILE" ]; then
    restore_tree "garmin session" "$GARMIN_FILE" "$GARMIN_DIR"
fi
echo "✓ restore complete"
