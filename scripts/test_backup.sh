#!/usr/bin/env bash
# Exercise the real backup and restore scripts without a running database.
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/bin" "$work/uploads" "$work/garmin"
export VITALS_BACKUP_DIR="$work/backups" VITALS_BACKUP_ONCE=1
export VITALS_UPLOADS_DIR="$work/uploads" VITALS_GARMIN_SESSION_DIR="$work/garmin"
export VITALS_BACKUP_OFFSITE_DIR="" VITALS_BACKUP_OFFSITE_CMD="" VITALS_BACKUP_ENCRYPT=""
export VITALS_RESTORE_DB_MODE=psql PATH="$work/bin:$PATH"
export RESTORE_LOG="$work/restore.sql"
printf '#!/bin/sh\nexit 0\n' > "$work/bin/pg_isready"
cat > "$work/bin/pg_dump" <<'EOF'
#!/bin/sh
echo 'SELECT 1;'
if [ "${PARTIAL_DUMP:-}" = 1 ]; then
    echo "SELECT 'PostgreSQL database dump complete';"
    exit 0
fi
echo '-- PostgreSQL database dump complete'
EOF
cat > "$work/bin/psql" <<'EOF'
#!/bin/sh
cat > "$RESTORE_LOG"
EOF
chmod +x "$work/bin/"*
status="$VITALS_BACKUP_DIR/status"
fail() { echo "FAIL: $*" >&2; exit 1; }

if PARTIAL_DUMP=1 sh backup.sh; then
    fail "incomplete SQL promoted to a backup"
fi
test -s "$status/backup_failed"
test ! -e "$status/backup_ok"
if compgen -G "$VITALS_BACKUP_DIR/vitals_*.sql.gz" >/dev/null; then
    fail "incomplete dump left a database archive"
fi

# A new installation has both mounts but no user files yet.
touch "$work/uploads/.gitkeep"
sh backup.sh
test -s "$status/backup_ok"
printf '123\n' > "$status/backup_ok"
if VITALS_UPLOADS_DIR="$work/missing" sh backup.sh; then
    fail "missing uploads reported as backed up"
fi
test -s "$status/backup_failed"
test "$(cat "$status/backup_ok")" = 123
if VITALS_GARMIN_SESSION_DIR="$work/missing" sh backup.sh; then
    fail "missing token store reported as backed up"
fi
printf 'photo' > "$work/uploads/sample.jpg"
printf 'session' > "$work/garmin/token"
sh backup.sh
test ! -e "$status/backup_failed"
test "$(cat "$status/backup_ok")" -gt 123
dump=$(ls -1 "$VITALS_BACKUP_DIR"/vitals_*.sql.gz | tail -1)
bash restore.sh --yes --force --db "$dump" \
    --uploads "$VITALS_BACKUP_DIR"/uploads_*.tar.gz --uploads-dir "$work/photos-out" \
    --garmin "$VITALS_BACKUP_DIR"/garmin_session_*.tar.gz --garmin-dir "$work/tokens-out"
cmp "$work/uploads/sample.jpg" "$work/photos-out/sample.jpg"
cmp "$work/garmin/token" "$work/tokens-out/token"
grep -q 'SELECT 1' "$RESTORE_LOG"
mv "$RESTORE_LOG" "$work/good.sql"

# gzip integrity alone doesn't prove that pg_dump finished.
printf 'SELECT 2;\n' | gzip > "$work/partial.sql.gz"
if bash restore.sh --yes --force --db "$work/partial.sql.gz"; then
    fail "incomplete SQL dump accepted"
fi
test ! -e "$RESTORE_LOG"
echo "Backup and restore checks passed"
