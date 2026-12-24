#!/bin/sh
# Periodic backup for Vitals: PostgreSQL, uploaded files (lab PDFs, body/progress
# photos) and the Garmin token store.
#
# Runs as the vitals_backup sidecar (postgres:18-alpine, which ships pg_dump).
# One pass dumps the database, verifies the dump, gzips it, archives uploads and
# the Garmin session volume, optionally copies/encrypts the artifacts offsite,
# eagerly prunes older than the retention window, and updates the status markers
# read by the app's /health. One pass on start, then once every 24h
# (VITALS_BACKUP_ONCE=1 runs a single pass and exits non-zero on any failure).
#
# Contract with /health (vitals-web/src/health.rs):
#   $BACKUP_DIR/status/backup_ok     unix timestamp of the last fully successful
#                                    pass (pg_dump + gzip + uploads + garmin +
#                                    offsite when configured)
#   $BACKUP_DIR/status/backup_failed reason of the latest failed pass
# Both are written atomically (.tmp -> mv). A pass only writes backup_ok after
# every component succeeded, and never deletes the previous backup_ok before a
# new success (so a transient failure ages into "stale" instead of erasing the
# last known-good timestamp). Any failure writes/updates backup_failed.
#
# The Garmin archive is small but it is the one file in this project that may be
# unrecoverable: Garmin's login flow changes without notice, so a lost token can
# mean the integration simply cannot be logged back in. Uploads hold medical
# documents and photos that cannot be re-derived either. The database can always
# be re-synced from Garmin; files and session cannot.
#
# A failed database dump is never promoted to a backup: plain /bin/sh has no
# pipefail, so `pg_dump | gzip` would report gzip's success and a dead pg_dump
# would leave an empty archive that looks like a normal one. The dump goes to an
# uncompressed temp file first, its own exit status and the trailer pg_dump writes
# only on completion are checked, and only then is it compressed and renamed.
#
# Offsite copy (optional):
#   VITALS_BACKUP_OFFSITE_DIR  directory (normally a mounted external disk/NFS/
#                              rclone staging dir) to copy each finished archive to
#   VITALS_BACKUP_OFFSITE_CMD  shell command run once per archive; the path is
#                              both $1 and $VITALS_BACKUP_FILE, e.g.
#                              'rclone copy "$1" remote:vitals-backups'
#   VITALS_BACKUP_ENCRYPT      age | gpg — encrypts offsite copies (requires
#                              VITALS_BACKUP_AGE_RECIPIENT or
#                              VITALS_BACKUP_GPG_RECIPIENT and the tool)
# Both source mounts must be readable. Empty directories are valid on a new
# installation, but a missing mount or a failed listing fails the pass.
#
# Each pass first waits for the database with pg_isready: after a host reboot the
# sidecar starts before Postgres accepts connections, and a refused first dump
# would keep /health red until the next pass a whole interval later. If the
# database is still not ready after the last attempt, the dump runs anyway and
# fails the normal way.
set -eu

BACKUP_DIR="${VITALS_BACKUP_DIR:-/backups}"
RETENTION_DAYS="${VITALS_BACKUP_RETENTION_DAYS:-7}"
INTERVAL_SECONDS="${VITALS_BACKUP_INTERVAL_SECONDS:-86400}"
GARMIN_SESSION_DIR="${VITALS_GARMIN_SESSION_DIR:-/garmin_session}"
UPLOADS_DIR="${VITALS_UPLOADS_DIR:-/uploads}"
ONCE="${VITALS_BACKUP_ONCE:-0}"
DB_WAIT_ATTEMPTS="${VITALS_BACKUP_DB_WAIT_ATTEMPTS:-60}"
DB_WAIT_POLL_SECONDS="${VITALS_BACKUP_DB_WAIT_POLL_SECONDS:-2}"
OFFSITE_DIR="${VITALS_BACKUP_OFFSITE_DIR:-}"
OFFSITE_CMD="${VITALS_BACKUP_OFFSITE_CMD:-}"
ENCRYPT="${VITALS_BACKUP_ENCRYPT:-}"
AGE_RECIPIENT="${VITALS_BACKUP_AGE_RECIPIENT:-}"
GPG_RECIPIENT="${VITALS_BACKUP_GPG_RECIPIENT:-}"
STATUS_DIR="$BACKUP_DIR/status"
OK_MARKER="$STATUS_DIR/backup_ok"
FAILED_MARKER="$STATUS_DIR/backup_failed"
DUMP_TRAILER="-- PostgreSQL database dump complete"

mkdir -p "$BACKUP_DIR" "$STATUS_DIR"
# Protect temporary SQL, session and photo files from creation, even if a
# backup is interrupted before the final chmod. Status markers stay readable.
umask 077
echo "[backup] starting — dir=$BACKUP_DIR uploads=$UPLOADS_DIR garmin=$GARMIN_SESSION_DIR retention=${RETENTION_DAYS}d interval=${INTERVAL_SECONDS}s"
if [ -n "$ENCRYPT" ] && [ -z "$OFFSITE_DIR" ] && [ -z "$OFFSITE_CMD" ]; then
    echo "[backup] WARN: VITALS_BACKUP_ENCRYPT=$ENCRYPT is set but no offsite target is configured — local backups stay unencrypted" >&2
fi
if [ -n "$OFFSITE_DIR" ] || [ -n "$OFFSITE_CMD" ]; then
    echo "[backup] offsite target configured (dir=${OFFSITE_DIR:-none}, cmd=$([ -n "$OFFSITE_CMD" ] && echo enabled || echo none), encrypt=${ENCRYPT:-none})"
fi

# Prints the newest file matching a glob pattern (names carry the timestamp, so
# the lexical maximum is the newest), or nothing when there is none.
newest() {
    ls -1 "$BACKUP_DIR"/$1 2>/dev/null | sort | tail -n 1
}

# Records a failed pass: appends the reason to the failure marker (atomically)
# and flips the per-pass status. Never touches an existing backup_ok marker.
fail_pass() {
    echo "[backup] ERROR: $1 (pass $ts)" >&2
    if [ -z "$failures" ]; then
        failures="$1"
    else
        failures="$failures; $1"
    fi
    fail_tmp="$FAILED_MARKER.tmp.$$"
    if printf '%s %s\n' "$ts" "$failures" > "$fail_tmp" \
        && chmod 644 "$fail_tmp" \
        && mv "$fail_tmp" "$FAILED_MARKER"; then
        :
    else
        rm -f "$fail_tmp"
        echo "[backup] ERROR: could not write failure marker $FAILED_MARKER" >&2
    fi
    pass_failed=1
}

wait_for_db() {
    attempt=1
    until pg_isready -q; do
        if [ "$attempt" -ge "$DB_WAIT_ATTEMPTS" ]; then
            echo "[backup] WARN: database not ready after $attempt attempts — dumping anyway" >&2
            return 0
        fi
        attempt=$((attempt + 1))
        sleep "$DB_WAIT_POLL_SECONDS"
    done
}

# Archives the contents of a directory as .tar.gz, atomically via .tmp.
archive_tree() {
    label="$1"
    src="$2"
    dst="$3"
    if [ ! -d "$src" ] || ! entries=$(ls -A1 "$src"); then
        fail_pass "cannot list $label directory at $src"
        return 1
    fi
    if [ -z "$entries" ] || [ "$entries" = ".gitkeep" ]; then
        echo "[backup] WARN: $label dir at $src is empty — not archived" >&2
        return 0
    fi
    if tar -czf "$dst.tmp" -C "$src" .; then
        if chmod 600 "$dst.tmp" && mv "$dst.tmp" "$dst"; then
            echo "[backup] wrote $dst ($(wc -c < "$dst") bytes)"
            return 0
        fi
        rm -f "$dst.tmp"
        fail_pass "$label archive could not be finalized"
        return 1
    fi
    rm -f "$dst.tmp"
    fail_pass "$label archive failed (tar -czf)"
    return 1
}

# Encrypts $1 into $2 (both files). The caller owns failure reporting/cleanup.
encrypt_to() {
    src="$1"
    dst="$2"
    case "$ENCRYPT" in
        age)
            if [ -z "$AGE_RECIPIENT" ]; then
                echo "[backup] ERROR: VITALS_BACKUP_AGE_RECIPIENT is required for age encryption" >&2
                return 1
            fi
            if ! command -v age >/dev/null 2>&1; then
                echo "[backup] ERROR: VITALS_BACKUP_ENCRYPT=age but the 'age' command is not installed" >&2
                return 1
            fi
            rm -f "$dst"
            if age -r "$AGE_RECIPIENT" -o "$dst" "$src" && chmod 600 "$dst"; then
                return 0
            fi
            rm -f "$dst"
            echo "[backup] ERROR: age encryption failed for $src" >&2
            return 1
            ;;
        gpg)
            if [ -z "$GPG_RECIPIENT" ]; then
                echo "[backup] ERROR: VITALS_BACKUP_GPG_RECIPIENT is required for gpg encryption" >&2
                return 1
            fi
            if ! command -v gpg >/dev/null 2>&1; then
                echo "[backup] ERROR: VITALS_BACKUP_ENCRYPT=gpg but the 'gpg' command is not installed" >&2
                return 1
            fi
            rm -f "$dst"
            if gpg --batch --yes --trust-model always --encrypt --recipient "$GPG_RECIPIENT" --output "$dst" "$src" \
                && chmod 600 "$dst"; then
                return 0
            fi
            rm -f "$dst"
            echo "[backup] ERROR: gpg encryption failed for $src" >&2
            return 1
            ;;
        *)
            echo "[backup] ERROR: unsupported VITALS_BACKUP_ENCRYPT=$ENCRYPT (use age or gpg)" >&2
            return 1
            ;;
    esac
}

# Copies one finished archive to the configured offsite target(s). Any failure
# calls fail_pass(), which makes the whole pass fail and writes backup_failed.
copy_offsite_one() {
    file="$1"
    [ -f "$file" ] || return 0
    name="${file##*/}"
    ext=""
    if [ "$ENCRYPT" = "age" ]; then ext=".age"; fi
    if [ "$ENCRYPT" = "gpg" ]; then ext=".gpg"; fi

    if [ -n "$OFFSITE_DIR" ]; then
        if ! mkdir -p "$OFFSITE_DIR" 2>/dev/null; then
            fail_pass "cannot create offsite dir $OFFSITE_DIR"
            return 0
        fi
        dest="$OFFSITE_DIR/$name$ext"
        tmp="$dest.tmp.$$"
        rm -f "$tmp"
        if [ -n "$ENCRYPT" ]; then
            if ! encrypt_to "$file" "$tmp"; then
                rm -f "$tmp"
                fail_pass "offsite encryption failed for $name"
                return 0
            fi
        else
            if ! cp "$file" "$tmp"; then
                rm -f "$tmp"
                fail_pass "offsite copy failed for $name"
                return 0
            fi
            if ! chmod 600 "$tmp" || [ "$(wc -c < "$file")" != "$(wc -c < "$tmp")" ]; then
                rm -f "$tmp"
                fail_pass "offsite copy verification failed for $name"
                return 0
            fi
        fi
        if ! mv "$tmp" "$dest"; then
            rm -f "$tmp"
            fail_pass "offsite copy could not be finalized for $name"
            return 0
        fi
        echo "[backup] offsite wrote $dest"
    fi

    if [ -n "$OFFSITE_CMD" ]; then
        send="$file"
        enc_dir=""
        if [ -n "$ENCRYPT" ]; then
            enc_dir="$(mktemp -d "$BACKUP_DIR/.offsite.XXXXXX" 2>/dev/null || true)"
            if [ -z "$enc_dir" ]; then
                fail_pass "could not create offsite staging dir for $name"
                return 0
            fi
            send="$enc_dir/$name$ext"
            if ! encrypt_to "$file" "$send"; then
                rm -rf "$enc_dir"
                fail_pass "offsite encryption failed for $name"
                return 0
            fi
        fi
        if VITALS_BACKUP_FILE="$send" sh -c "$OFFSITE_CMD" vitals-backup "$send"; then
            echo "[backup] offsite command ok for $name"
        else
            fail_pass "offsite command failed for $name"
        fi
        if [ -n "$enc_dir" ]; then
            rm -rf "$enc_dir"
        fi
    fi
}

while true; do
    wait_for_db
    ts="$(date +%Y%m%d_%H%M%S)"
    pass_failed=0
    failures=""
    dump_out=""
    uploads_out=""
    garmin_out=""
    echo "[backup] pass $ts starting"

    out="$BACKUP_DIR/vitals_${ts}.sql.gz"
    raw="$BACKUP_DIR/vitals_${ts}.sql.tmp"
    # PGHOST/PGUSER/PGPASSWORD/PGDATABASE come from the environment (compose).
    if ! pg_dump --no-owner --no-privileges > "$raw"; then
        fail_pass "pg_dump exited with an error"
    elif ! tail -n 5 "$raw" | grep -Fxq -- "$DUMP_TRAILER"; then
        fail_pass "dump is incomplete (no completion trailer)"
    elif ! gzip -c "$raw" > "$out.tmp"; then
        fail_pass "gzip failed"
    elif chmod 600 "$out.tmp" && mv "$out.tmp" "$out"; then
        echo "[backup] wrote $out ($(wc -c < "$out") bytes)"
        dump_out="$out"
    else
        fail_pass "database dump could not be finalized"
    fi
    rm -f "$raw" "$out.tmp"

    # Uploaded lab documents / body & progress photos (read-only mount).
    uploads_out="$BACKUP_DIR/uploads_${ts}.tar.gz"
    if ! archive_tree "uploads" "$UPLOADS_DIR" "$uploads_out"; then
        uploads_out=""
    fi
    if [ ! -f "$uploads_out" ]; then
        uploads_out=""
    fi

    # Garmin token store (read-only mount of the vitals_garmin_session volume).
    garmin_out="$BACKUP_DIR/garmin_session_${ts}.tar.gz"
    if ! archive_tree "garmin session" "$GARMIN_SESSION_DIR" "$garmin_out"; then
        garmin_out=""
    fi
    if [ ! -f "$garmin_out" ]; then
        garmin_out=""
    fi

    # Offsite copy/encryption runs only after the local pass produced its
    # archives cleanly; any copy error fails the pass.
    if [ -n "$OFFSITE_DIR" ] || [ -n "$OFFSITE_CMD" ]; then
        if [ "$pass_failed" -eq 0 ]; then
            copy_offsite_one "$dump_out"
            if [ "$pass_failed" -eq 0 ] && [ -n "$uploads_out" ]; then
                copy_offsite_one "$uploads_out"
            fi
            if [ "$pass_failed" -eq 0 ] && [ -n "$garmin_out" ]; then
                copy_offsite_one "$garmin_out"
            fi
        else
            echo "[backup] WARN: skipping offsite copy because the local pass failed" >&2
        fi
    fi

    # Status contract: backup_ok only after a complete pass, backup_failed on
    # any failure. The old backup_ok is left untouched until the atomic rename
    # below succeeds, and is not removed on failure (freshness handles staleness).
    if [ "$pass_failed" -eq 0 ]; then
        now="$(date +%s)"
        ok_tmp="$OK_MARKER.tmp.$$"
        if printf '%s\n' "$now" > "$ok_tmp" \
            && chmod 644 "$ok_tmp" \
            && mv "$ok_tmp" "$OK_MARKER"; then
            rm -f "$FAILED_MARKER"
            echo "[backup] pass $ts complete — wrote backup_ok ($now)"
        else
            rm -f "$ok_tmp"
            fail_pass "could not write backup_ok marker"
        fi
    else
        echo "[backup] pass $ts failed: $failures — previous backup_ok preserved (if any)" >&2
    fi

    # Rotation: drop backups older than the retention window — but never the
    # newest one of each kind, so a failing streak longer than the window still
    # leaves the last good copy on disk.
    keep_dump="$(newest 'vitals_*.sql.gz')"
    keep_tokens="$(newest 'garmin_session_*.tar.gz')"
    keep_uploads="$(newest 'uploads_*.tar.gz')"
    deleted="$(find "$BACKUP_DIR" \( -name 'vitals_*.sql.gz' -o -name 'garmin_session_*.tar.gz' -o -name 'uploads_*.tar.gz' \) -type f -mtime +"$RETENTION_DAYS" \
        ! -path "${keep_dump:-/nonexistent}" ! -path "${keep_tokens:-/nonexistent}" ! -path "${keep_uploads:-/nonexistent}" -print -delete | wc -l)"
    if [ "$deleted" -gt 0 ]; then
        echo "[backup] pruned $deleted file(s) older than ${RETENTION_DAYS}d"
    fi

    if [ "$ONCE" = "1" ]; then
        if [ "$pass_failed" -eq 0 ]; then
            exit 0
        fi
        exit 1
    fi
    sleep "$INTERVAL_SECONDS"
done
