#!/usr/bin/env bash
# Run in the application container. Use the online backup API even in WAL mode.
set -euo pipefail
umask 077
root=/backups
mkdir -p "$root/status"
work=$(mktemp -d "$root/.snapshot.XXXXXXXX")
cleanup() {
  local code=$?
  if (( code != 0 )); then date +%s > "$root/status/backup_failed"; fi
  rm -rf -- "$work"
}
trap cleanup EXIT
day=$(date -u +%F)
name="daily-$day.tar.zst"
if [[ -n "${VITALS_BACKUP_AGE_RECIPIENT:-}" ]]; then name+=.age; fi
if [[ -s "$root/$name" && ! -f "$root/status/backup_failed" && -s "$root/status/backup_ok" ]]; then exit 0; fi
if [[ -n "${VITALS_BACKUP_ENCRYPT:-}" && -z "${VITALS_BACKUP_AGE_RECIPIENT:-}" ]]; then
  echo "Set an age recipient for encrypted snapshots" >&2
  exit 1
fi
vitals snapshot /data/db/vitals.db "$work/vitals.db"
tar -C "$work" -cf - vitals.db -C /app/web/static uploads -C /data garmin_session | zstd -q -T1 -3 -o "$work/snapshot"
zstd -qdc "$work/snapshot" | tar -tf - >/dev/null
if [[ "$name" == *.age ]]; then
  age -r "$VITALS_BACKUP_AGE_RECIPIENT" -o "$work/encrypted" "$work/snapshot"
  mv "$work/encrypted" "$work/snapshot"
fi
mv "$work/snapshot" "$root/$name"
if [[ -n "${VITALS_BACKUP_OFFSITE_DIR:-}" ]]; then
  cp "$root/$name" "$VITALS_BACKUP_OFFSITE_DIR/$name"
fi
# Hard links avoid storing multiple copies of the same daily snapshot.
if [[ $(date -u +%u) == 1 ]]; then ln -f "$root/$name" "$root/${name/daily/weekly}"; fi
if [[ $day == *-01 ]]; then ln -f "$root/$name" "$root/${name/daily/monthly}"; fi
for spec in daily:7 weekly:4 monthly:12; do
  mapfile -t files < <(find "$root" -maxdepth 1 -type f -name "${spec%:*}-????-??-??.tar.zst*" | sort -r)
  for old in "${files[@]:${spec#*:}}"; do rm -- "$old"; done
done
date +%s > "$work/ok"
mv "$work/ok" "$root/status/backup_ok"
rm -f "$root/status/backup_failed"
echo "Verified snapshot $name"
