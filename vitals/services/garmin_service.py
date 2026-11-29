"""Garmin activity & recovery service (module 6).

Owns the garmin domain:

  * **Daily sync** — pull the day's sub-metrics, keep the full payload in
    ``raw_payloads``, and normalise the wide ``garmin_daily`` row (sleep, HRV,
    RHR, stress, Body Battery, steps, calories, HR, intensity minutes, training
    readiness, …). Upsert by date, so re-syncing a day refreshes it.
  * **Intraday series** — the stress / Body Battery curves inside the same
    payload (~480 samples each per day) land in ``garmin_intraday``, one row per
    sample. Re-import rebuilds a day+series wholesale.
  * **Weight bridge** — a Garmin weigh-in for a date is pushed into the weight
    domain as a ``garmin_api`` row, where the weight service's manual-over-Garmin
    priority already lets a manual entry supersede it.
  * **Activities** — recorded sport sessions, upserted by Garmin activity id.
  * **Recovery advice** — a passive read (Sleep Score < 60 or Body Battery < 40)
    surfaced in the training block; never a popup.
  * **Auth/MFA alert** — a login/MFA failure raises a critical ``warn`` system
    alert (the user re-seeds the token store out-of-band).
  * **Health Auto Export** — a REST backup channel: parse the uploaded JSON into
    ``garmin_daily`` rows (``source='health_auto_export'``).

Normalisation (``_normalize_daily``) is pure and unit-tested; the service is
handed a client (tests pass a fake), never touching the network itself.
"""
from __future__ import annotations

import logging
import statistics
from contextlib import asynccontextmanager
from datetime import date as date_type, datetime, timedelta, timezone
from typing import Any, AsyncIterator, Optional, Sequence

from sqlalchemy import func, or_, select
from sqlalchemy.ext.asyncio import AsyncSession

from vitals.enums import Severity, Source
from vitals.i18n import t
from vitals.integrations.garmin_client import (
    FAILED_KEY,
    GarminAuthError,
    GarminLoginThrottled,
    GarminMFARequired,
)
from vitals.models.garmin import (
    DOMAIN,
    SERIES_BODY_BATTERY,
    SERIES_HEART_RATE,
    SERIES_SLEEP_BB,
    SERIES_SLEEP_HR,
    SERIES_SLEEP_HRV,
    SERIES_SLEEP_MOVEMENT,
    SERIES_SLEEP_RESPIRATION,
    SERIES_SLEEP_SPO2,
    SERIES_SLEEP_STRESS,
    SERIES_STRESS,
    GarminActivity,
    GarminDaily,
    GarminIntraday,
)
from vitals.models.app_settings import AppSetting
from vitals.models.raw_payload import RawPayload
from vitals.scheduler.scheduler_lock import scheduler_lock
from vitals.services import alerts_service, raw_payload_service, weight_service
from vitals.utils.timeutils import now_local, to_local_naive

logger = logging.getLogger(__name__)

AUTH_ALERT_KEY = "garmin.auth"
TOKEN_ALERT_KEY = "garmin.token_cache"
# One alert per sub-metric that keeps failing upstream (entity = the bundle key).
METRIC_ALERT_KEY = "garmin.metric_failing"
# Consecutive full syncs a sub-metric may fail before it is surfaced. One 429 is
# noise; the same metric missing from three polls in a row is a day at risk.
METRIC_FAILURE_STREAK = 3
METRIC_FAILURES_SETTING = "garmin.metric_failures"

# Every Garmin pull — the scheduled poll, the brief's own pull, the MCP tool, the
# web button and the light pulse — shares this one lock, so two of them never hit
# the account at the same minute (doubling the request volume is what earns the
# 429s that leave sub-metrics empty). Long enough for a 30-day MCP backfill.
PULL_LOCK_ID = "garmin"
PULL_LOCK_TTL = 1800
# What a pull reports when another one already holds the lock.
SYNC_BUSY = "busy"

SLEEP_SCORE_FLOOR = 60
BODY_BATTERY_FLOOR = 40
SPO2_FLOOR = 90


# ── Pure extraction helpers ───────────────────────────────────────────────────
def _dig(payload: Any, *path: str) -> Any:
    """Walk nested dict keys, tolerating missing keys / non-dicts → None."""
    cur = payload
    for key in path:
        if not isinstance(cur, dict):
            return None
        cur = cur.get(key)
    return cur


def _num(value: Any) -> Optional[float]:
    try:
        return float(value) if value is not None else None
    except (ValueError, TypeError):
        return None


def _intish(value: Any) -> Optional[int]:
    n = _num(value)
    return int(round(n)) if n is not None else None


def _first(*values: Any) -> Any:
    """First non-None value (key-fallback chains across Garmin shape variants)."""
    for v in values:
        if v is not None:
            return v
    return None


def _strip_level_suffix(phrase: Optional[str]) -> Optional[str]:
    """Garmin's training-status feedback phrase carries a numeric intensity
    level suffix (e.g. ``"PRODUCTIVE_1"``) the wide column doesn't need -- the
    raw phrase is still kept in ``raw_payloads``."""
    if not isinstance(phrase, str):
        return phrase
    base, _, suffix = phrase.rpartition("_")
    return base if base and suffix.isdigit() else phrase


def _parse_sleep_boundary(sleep_dto: dict, prefix: str) -> Optional[datetime]:
    """Sleep bed/wake timestamp (``prefix`` is e.g. ``"sleepStart"``) -> local
    naive datetime.

    Garmin ships both a ``*TimestampGMT`` (a true UTC epoch, converted the same
    way as ``_parse_activity_start``) and a ``*TimestampLocal`` variant whose ms
    count already bakes the local offset in -- decoding THAT as UTC and just
    stripping tzinfo gives the right wall-clock time directly; running it through
    ``to_local_naive`` too would shift it a second time. GMT is preferred when
    both are present since it's unambiguous."""
    gmt_ms = _num(sleep_dto.get(f"{prefix}TimestampGMT"))
    if gmt_ms is not None:
        return to_local_naive(datetime.fromtimestamp(gmt_ms / 1000, tz=timezone.utc))
    local_ms = _num(sleep_dto.get(f"{prefix}TimestampLocal"))
    if local_ms is not None:
        return datetime.fromtimestamp(local_ms / 1000, tz=timezone.utc).replace(tzinfo=None)
    return None


# ── Intraday series (stress / Body Battery curves) ────────────────────────────
def _epoch_ms_to_local(value: Any) -> Optional[datetime]:
    """Garmin's intraday timestamps are true UTC epoch **milliseconds** (unlike
    the sleep DTO's ``*Local`` variant, which pre-bakes the offset)."""
    ms = _num(value)
    if ms is None:
        return None
    return to_local_naive(datetime.fromtimestamp(ms / 1000, tz=timezone.utc))


def _descriptor_index(descriptors: Any, wanted_key: str) -> Optional[int]:
    """Column position of ``wanted_key`` in a positional intraday array, read from
    the descriptor list Garmin ships next to it.

    Worth the indirection because the shapes genuinely differ per endpoint:
    ``get_stress_data`` returns Body Battery as ``[ts, status, level, version]``
    while ``get_body_battery`` returns ``[ts, level]`` — hard-coding a position
    would silently store the *status* column for one of them. Both the key and
    index field names also vary (``key``/``index`` for stress,
    ``bodyBatteryValueDescriptor*`` for Body Battery), hence the fallbacks."""
    if not isinstance(descriptors, list):
        return None
    for item in descriptors:
        if not isinstance(item, dict):
            continue
        key = _first(item.get("key"), item.get("bodyBatteryValueDescriptorKey"))
        if key == wanted_key:
            return _intish(_first(
                item.get("index"), item.get("bodyBatteryValueDescriptorIndex")
            ))
    return None


def _parse_intraday_points(
    rows: Any, *, value_index: Optional[int] = None
) -> list[tuple[datetime, float]]:
    """``[[epoch_ms, value, …], …]`` → ``[(local_ts, value), …]``, sorted by time.

    ``value_index`` comes from the descriptor list; without one we take the first
    numeric column after the timestamp, which lands on the value in every shape
    Garmin has been seen to return. Negative readings are Garmin's sentinels
    (stress ``-1`` = no reading, ``-2`` = watch off the wrist) and are dropped —
    they are absence of data, not a measurement, and would drag any average down.
    The raw array is kept whole in ``raw_payloads`` regardless."""
    out: list[tuple[datetime, float]] = []
    if not isinstance(rows, list):
        return out
    for row in rows:
        if not isinstance(row, (list, tuple)) or len(row) < 2:
            continue
        ts = _epoch_ms_to_local(row[0])
        if ts is None:
            continue
        if value_index is not None and 0 <= value_index < len(row):
            value = _num(row[value_index])
        else:
            value = next((v for v in (_num(c) for c in row[1:]) if v is not None), None)
        if value is None or value < 0:
            continue
        out.append((ts, value))
    out.sort(key=lambda p: p[0])
    return out


def _intraday_series(raw: dict) -> dict[str, list[tuple[datetime, float]]]:
    """Every intraday curve in the day's bundle, keyed by ``series_type``. Pure.

    The whole-day stress and Body Battery curves ride in the one
    ``get_stress_data`` payload at full ~3-minute resolution; the separate
    ``get_body_battery`` payload only carries inflection points, so it's a
    fallback for when the stress payload came back without the array. The
    whole-day heart rate comes from ``get_heart_rates`` and the night's seven
    series from ``get_sleep_data``; all of them join here, so ``ingest_daily``
    stores every curve through one loop."""
    stress_payload = raw.get("stress") or {}

    stress_rows = stress_payload.get("stressValuesArray")
    stress_index = _descriptor_index(
        stress_payload.get("stressValueDescriptorsDTOList"), "stressLevel"
    )

    bb_rows = stress_payload.get("bodyBatteryValuesArray")
    bb_descriptors = stress_payload.get("bodyBatteryValueDescriptorsDTOList")
    if not bb_rows:
        bb_payload = raw.get("body_battery")
        bb0 = bb_payload[0] if isinstance(bb_payload, list) and bb_payload else bb_payload
        if isinstance(bb0, dict):
            bb_rows = bb0.get("bodyBatteryValuesArray")
            bb_descriptors = _first(
                bb0.get("bodyBatteryValueDescriptorDTOList"),
                bb0.get("bodyBatteryValueDescriptorsDTOList"),
            )
    bb_index = _descriptor_index(bb_descriptors, "bodyBatteryLevel")

    hr_payload = raw.get("heart_rate") or {}
    hr_rows = hr_payload.get("heartRateValues")
    # Garmin ships ``[ts, null]`` for the minutes the watch wasn't measuring;
    # _parse_intraday_points drops those alongside the negative sentinels.
    hr_index = _descriptor_index(hr_payload.get("heartRateValueDescriptors"), "heartrate")

    return {
        SERIES_STRESS: _parse_intraday_points(stress_rows, value_index=stress_index),
        SERIES_BODY_BATTERY: _parse_intraday_points(bb_rows, value_index=bb_index),
        SERIES_HEART_RATE: _parse_intraday_points(hr_rows, value_index=hr_index),
        **_sleep_intraday_series(raw),
    }


# ── The night's series (sleep detail, level B) ────────────────────────────────
# Each nightly array in the one ``get_sleep_data`` payload: the series it feeds,
# its key, and the field names holding the sample's moment and value. The shapes
# genuinely differ per array — verified against the watch's own responses — so
# this table is the parser: most ship an epoch-ms ``startGMT`` + ``value``, but
# respiration renames both fields, SpO2 renames both *and* ships an ISO string,
# and movement ships an ISO string with its own value field.
_SLEEP_SERIES = (
    (SERIES_SLEEP_HR, "sleepHeartRate", "startGMT", "value"),
    (SERIES_SLEEP_STRESS, "sleepStress", "startGMT", "value"),
    (SERIES_SLEEP_BB, "sleepBodyBattery", "startGMT", "value"),
    (SERIES_SLEEP_HRV, "hrvData", "startGMT", "value"),
    (SERIES_SLEEP_RESPIRATION, "wellnessEpochRespirationDataDTOList",
     "startTimeGMT", "respirationValue"),
    (SERIES_SLEEP_SPO2, "wellnessEpochSPO2DataDTOList", "epochTimestamp", "spo2Reading"),
    (SERIES_SLEEP_MOVEMENT, "sleepMovement", "startGMT", "activityLevel"),
)

# ``sleepLevels.activityLevel`` is a stage code, not a measurement.
_SLEEP_STAGE_NAMES = {0: "deep", 1: "light", 2: "rem", 3: "awake"}


def _gmt_moment(value: Any) -> Optional[datetime]:
    """A nightly timestamp in either shape Garmin uses → local naive.

    Epoch ms for most arrays, but an ISO-8601 string for sleepLevels /
    sleepMovement / the SpO2 epochs. The string carries no offset marker yet is
    GMT, so it needs the same UTC→local conversion as the epochs — reading it as
    already-local would smear the whole night by the offset and put stages and
    heart rate on two different timelines."""
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return _epoch_ms_to_local(value)
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        parsed = datetime.fromisoformat(value.strip().replace("Z", "+00:00"))
    except ValueError:
        return None
    # to_local_naive() reads a naive value as UTC, which is exactly what these are.
    return to_local_naive(parsed)


def _parse_sleep_points(
    rows: Any, ts_key: str, value_key: str
) -> list[tuple[datetime, float]]:
    """``[{ts_key: …, value_key: …}, …]`` → ``[(local_ts, value), …]``, by time.

    Negatives are dropped for the same reason as the whole-day curves: Garmin's
    ``-1``/``-2`` are "no reading" / "off the wrist" sentinels, not measurements.
    Zero is kept — a movement level of 0.0 means lying perfectly still, which is
    a reading. The raw array stays whole in ``raw_payloads`` either way."""
    out: list[tuple[datetime, float]] = []
    if not isinstance(rows, list):
        return out
    for row in rows:
        if not isinstance(row, dict):
            continue
        ts = _gmt_moment(row.get(ts_key))
        value = _num(row.get(value_key))
        if ts is None or value is None or value < 0:
            continue
        out.append((ts, value))
    out.sort(key=lambda p: p[0])
    return out


def _sleep_intraday_series(raw: dict) -> dict[str, list[tuple[datetime, float]]]:
    """Every nightly point series in the day's bundle, keyed by ``series_type``."""
    sleep = raw.get("sleep")
    if not isinstance(sleep, dict):
        sleep = {}
    return {
        series_type: _parse_sleep_points(sleep.get(key), ts_key, value_key)
        for series_type, key, ts_key, value_key in _SLEEP_SERIES
    }


def _parse_sleep_intervals(rows: Any, value_key: str, out_key: str) -> Optional[list]:
    """A nightly *interval* array → ``[{"start", "end", <out_key>}, …]``.

    Spans, not samples, so they can't be point series — they go in a JSONB column
    on the night's row. Timestamps are stored as ISO strings because JSON has no
    datetime, and the chart plots them as-is."""
    if not isinstance(rows, list) or not rows:
        return None
    out: list[dict] = []
    for item in rows:
        if not isinstance(item, dict):
            continue
        start = _gmt_moment(item.get("startGMT"))
        end = _gmt_moment(item.get("endGMT"))
        if start is None or end is None:
            continue
        out.append({
            "start": start.isoformat(),
            "end": end.isoformat(),
            out_key: _intish(item.get(value_key)),
        })
    # ISO strings sort chronologically as text; Garmin ships these in order, but
    # the hypnogram is drawn straight from this list so don't rely on it.
    out.sort(key=lambda s: s["start"])
    return out or None


def _normalize_sleep_stages(raw: dict) -> Optional[list]:
    """The hypnogram from ``sleepLevels`` — the stage code resolved to a name."""
    stages = _parse_sleep_intervals(_dig(raw, "sleep", "sleepLevels"), "activityLevel", "stage")
    if stages is None:
        return None
    for stage in stages:
        stage["stage"] = _SLEEP_STAGE_NAMES.get(stage["stage"], "unknown")
    return stages


def _normalize_breathing_events(raw: dict) -> Optional[list]:
    """``breathingDisruptionData`` — severity spans across the night. The
    undisturbed (``value`` 0) spans are kept too: dropping them would erase the
    difference between "measured and fine" and "never measured"."""
    return _parse_sleep_intervals(
        _dig(raw, "sleep", "breathingDisruptionData"), "value", "value"
    )


async def ingest_intraday(
    session: AsyncSession,
    on_date: date_type,
    series_type: str,
    points: Sequence[tuple[datetime, float]],
    *,
    raw_payload_id: Optional[int] = None,
    source: str = Source.GARMIN_API.value,
) -> int:
    """Replace the day's samples for one ``series_type``. Returns rows written.

    Rebuild-on-reimport (delete + insert, like ``hevy_service._upsert_workout``
    does with its children) rather than a per-sample upsert: Garmin re-models the
    whole curve as later readings arrive, so the array is the unit of truth, not
    the point. An **empty** ``points`` is a no-op — a poll that came back without
    the array is a hiccup, and must not delete samples already captured. Does not
    commit."""
    if not points:
        return 0
    await session.execute(
        GarminIntraday.__table__.delete().where(
            GarminIntraday.date == on_date,
            GarminIntraday.series_type == series_type,
        )
    )
    session.add_all([
        GarminIntraday(
            date=on_date,
            domain=DOMAIN,
            source=source,
            raw_payload_id=raw_payload_id,
            series_type=series_type,
            ts=ts,
            value=value,
        )
        for ts, value in points
    ])
    await session.flush()
    return len(points)


def _normalize_daily(raw: dict) -> dict:
    """Reduce the raw per-day sub-payload bundle to ``garmin_daily`` column values.
    Pure (no DB); every field defaults to None so a sparse day is fine."""
    summary = raw.get("summary") or {}
    sleep_dto = _dig(raw, "sleep", "dailySleepDTO") or {}
    hrv = _dig(raw, "hrv", "hrvSummary") or {}
    tr = raw.get("training_readiness")
    tr0 = tr[0] if isinstance(tr, list) and tr else (tr if isinstance(tr, dict) else {})
    mm = raw.get("max_metrics")
    mm0 = mm[0] if isinstance(mm, list) and mm else (mm if isinstance(mm, dict) else {})
    ts_map = _dig(raw, "training_status", "mostRecentTrainingStatus", "latestTrainingStatusData")
    ts0 = next(iter(ts_map.values()), {}) if isinstance(ts_map, dict) else {}
    if not isinstance(ts0, dict):
        ts0 = {}
    acute_load_dto = ts0.get("acuteTrainingLoadDTO") or {}

    return {
        # Sleep
        "sleep_seconds": _intish(sleep_dto.get("sleepTimeSeconds")),
        "sleep_score": _intish(_dig(sleep_dto, "sleepScores", "overall", "value")),
        "deep_sleep_seconds": _intish(sleep_dto.get("deepSleepSeconds")),
        "light_sleep_seconds": _intish(sleep_dto.get("lightSleepSeconds")),
        "rem_sleep_seconds": _intish(sleep_dto.get("remSleepSeconds")),
        "awake_seconds": _intish(sleep_dto.get("awakeSleepSeconds")),
        "sleep_start": _parse_sleep_boundary(sleep_dto, "sleepStart"),
        "sleep_end": _parse_sleep_boundary(sleep_dto, "sleepEnd"),
        "awake_count": _intish(sleep_dto.get("awakeCount")),
        "restless_moments": _intish(_first(
            sleep_dto.get("restlessMomentsCount"),
            _dig(raw, "sleep", "restlessMomentsCount"),
        )),
        "avg_sleep_stress": _intish(sleep_dto.get("avgSleepStress")),
        "avg_sleep_hr": _intish(sleep_dto.get("avgHeartRate")),
        "spo2_lowest": _intish(sleep_dto.get("lowestSpO2Value")),
        "respiration_lowest": _num(sleep_dto.get("lowestRespirationValue")),
        "respiration_highest": _num(sleep_dto.get("highestRespirationValue")),
        "body_battery_change": _intish(_dig(raw, "sleep", "bodyBatteryChange")),
        "breathing_disruption": sleep_dto.get("breathingDisruptionSeverity"),
        "sleep_need_actual": _intish(_first(
            _dig(sleep_dto, "nextSleepNeed", "actual"),
            _dig(raw, "sleep", "nextSleepNeed", "actual"),
        )),
        "sleep_stages": _normalize_sleep_stages(raw),
        "breathing_events": _normalize_breathing_events(raw),
        # Heart / HRV / respiration
        "resting_hr": _intish(_first(summary.get("restingHeartRate"), _dig(raw, "rhr", "restingHeartRate"))),
        "avg_hr": _intish(summary.get("averageHeartRate")),
        "max_hr": _intish(summary.get("maxHeartRate")),
        "min_hr": _intish(summary.get("minHeartRate")),
        "hrv_avg": _num(_first(hrv.get("lastNightAvg"), hrv.get("weeklyAvg"))),
        "hrv_status": hrv.get("status"),
        "avg_respiration": _num(summary.get("avgWakingRespirationValue")),
        "spo2_avg": _num(_first(summary.get("averageSpo2"), summary.get("averageSpo2Value"))),
        # Stress / Body Battery
        "avg_stress": _intish(summary.get("averageStressLevel")),
        "max_stress": _intish(summary.get("maxStressLevel")),
        "body_battery_high": _intish(summary.get("bodyBatteryHighestValue")),
        "body_battery_low": _intish(summary.get("bodyBatteryLowestValue")),
        # Activity / energy
        "steps": _intish(summary.get("totalSteps")),
        "floors_climbed": _intish(summary.get("floorsAscended")),
        "active_calories": _intish(summary.get("activeKilocalories")),
        "bmr_calories": _intish(summary.get("bmrKilocalories")),
        "total_calories": _intish(summary.get("totalKilocalories")),
        "intensity_minutes_moderate": _intish(summary.get("moderateIntensityMinutes")),
        "intensity_minutes_vigorous": _intish(summary.get("vigorousIntensityMinutes")),
        # Training
        "training_readiness": _intish(tr0.get("score") if isinstance(tr0, dict) else None),
        "vo2max": _num(_dig(mm0, "generic", "vo2MaxValue") if isinstance(mm0, dict) else None),
        "training_status": _strip_level_suffix(ts0.get("trainingStatusFeedbackPhrase")),
        "acute_load": _num(acute_load_dto.get("acuteTrainingLoad")),
        "load_ratio": _num(acute_load_dto.get("acwrPercent")),
    }


def _extract_weight_kg(raw: dict) -> Optional[float]:
    """Garmin weigh-in (grams) → kg, if the day had one."""
    grams = _first(
        _dig(raw, "body_composition", "totalAverage", "weight"),
        _dig(raw, "summary", "weight"),
    )
    kg = _num(grams)
    if kg is None:
        return None
    # Garmin reports weight in grams; guard the odd payload already in kg.
    return round(kg / 1000.0, 2) if kg > 1000 else round(kg, 2)


# ── Daily upsert ──────────────────────────────────────────────────────────────
async def get_daily(session: AsyncSession, on_date: date_type) -> Optional[GarminDaily]:
    result = await session.execute(select(GarminDaily).where(GarminDaily.date == on_date))
    return result.scalars().first()


def merge_daily_bundle(stored: Any, fresh: dict) -> dict:
    """The day's bundle after a fetch: ``fresh`` over what is already stored.

    A sub-metric that failed upstream (listed under ``FAILED_KEY``) or came back
    ``None`` never replaces a stored value — a 429 on the last poll before
    midnight would otherwise erase last night's sleep for good, raw copy
    included, since the next polls no longer cover that day. Keys the fresh
    bundle does not carry are kept as stored, the same contract :func:`pulse`
    relies on. The failure list itself is not stored."""
    failed = set(fresh.get(FAILED_KEY) or ())
    merged = {k: v for k, v in stored.items() if k != FAILED_KEY} if isinstance(stored, dict) else {}
    for key, value in fresh.items():
        if key == FAILED_KEY:
            continue
        if (value is None or key in failed) and merged.get(key) is not None:
            continue
        merged[key] = value
    return merged


async def ingest_daily(
    session: AsyncSession,
    on_date: date_type,
    raw: dict,
    *,
    source: str = Source.GARMIN_API.value,
) -> GarminDaily:
    """Store the raw bundle, upsert the normalized daily row, rebuild the day's
    intraday series, and bridge any weigh-in into the weight domain. Does not
    commit."""
    # A daily bundle may contain a weight. Take the shared operation lock before
    # touching raw/daily rows so every overlapping sync follows one lock order:
    # advisory → raw/day → weight/outbox. Acquiring it later inside log_weight
    # allows the inverse order and a real PostgreSQL deadlock.
    from vitals.services import garmin_weight_service

    await garmin_weight_service.lock_active_weight_change(session)
    external_id = f"daily:{on_date.isoformat()}"
    stored = await raw_payload_service.find_raw_payload(
        session, domain=DOMAIN, source=source, external_id=external_id
    )
    fresh = raw
    raw = merge_daily_bundle(stored.payload if stored is not None else None, fresh)
    raw_row = await raw_payload_service.upsert_raw_payload(
        session,
        domain=DOMAIN,
        source=source,
        external_id=external_id,
        payload=raw,
    )
    fields = _normalize_daily(raw)

    row = await get_daily(session, on_date)
    if row is None:
        row = GarminDaily(date=on_date, domain=DOMAIN)
        session.add(row)
    row.source = source
    row.raw_payload_id = raw_row.id
    for key, value in fields.items():
        setattr(row, key, value)
    await session.flush()
    raw_row.processed_at = now_local()

    # Series from this fetch only: a merged-in stored payload would rebuild a
    # curve already on disk, and a stale ``body_battery`` fallback would replace
    # the full-resolution stress-payload curve with its few inflection points.
    for series_type, points in _intraday_series(fresh).items():
        await ingest_intraday(
            session, on_date, series_type, points,
            raw_payload_id=raw_row.id, source=source,
        )

    weight_kg = _extract_weight_kg(raw)
    # A weight the owner deleted for this date (his own, echoed back by Garmin
    # after export, or a Garmin reading he threw out) stays deleted.
    if weight_kg is not None and not await weight_service.is_rejected_import(
        session, on_date, weight_kg
    ):
        # The weight service enforces manual-over-Garmin priority for the date.
        await weight_service.log_weight(
            session, on_date=on_date, weight_kg=weight_kg, source=Source.GARMIN_API.value
        )
    return row


async def reparse_daily_from_raw(session: AsyncSession, raw_row: RawPayload) -> GarminDaily:
    """Re-run the current parser against a daily payload already on disk — no
    Garmin call. Recovers columns/series the parser gained after this row was
    fetched (get_sleep_data/get_stress_data always returned the full response;
    early versions of this parser just discarded most of it). Preserves
    ``fetched_at``: this is a reparse, not a real fetch, so the original
    upstream timestamp stays more accurate than "now". Does not commit."""
    on_date = date_type.fromisoformat(raw_row.external_id.split(":", 1)[1])
    original_fetched_at = raw_row.fetched_at
    row = await ingest_daily(session, on_date, raw=raw_row.payload)
    raw_row.fetched_at = original_fetched_at
    return row


# ── Activities ────────────────────────────────────────────────────────────────
async def ingest_activities(session: AsyncSession, activities: Sequence[dict]) -> int:
    """Upsert recorded activities by Garmin activity id. Returns rows written."""
    written = 0
    for raw in activities:
        external_id = str(raw.get("activityId") or raw.get("activityid") or "").strip()
        if not external_id:
            continue
        raw_row = await raw_payload_service.upsert_raw_payload(
            session,
            domain=DOMAIN,
            source=Source.GARMIN_API.value,
            external_id=f"activity:{external_id}",
            payload=raw,
        )
        start = _parse_activity_start(raw)
        result = await session.execute(
            select(GarminActivity).where(GarminActivity.external_id == external_id)
        )
        row = result.scalars().first()
        if row is None:
            row = GarminActivity(external_id=external_id, domain=DOMAIN)
            session.add(row)
        row.source = Source.GARMIN_API.value
        row.raw_payload_id = raw_row.id
        row.date = (start or now_local()).date()
        row.activity_type = _dig(raw, "activityType", "typeKey") or raw.get("activityType")
        row.name = raw.get("activityName")
        row.start_time = start
        row.duration_seconds = _intish(raw.get("duration"))
        row.distance_m = _num(raw.get("distance"))
        row.calories = _intish(raw.get("calories"))
        row.avg_hr = _intish(raw.get("averageHR"))
        row.max_hr = _intish(raw.get("maxHR"))
        # Per-activity detail. Scalars are already on the summary; the two
        # arrays come from the best-effort detail bundle merged under ``_details``.
        row.elevation_gain_m = _num(raw.get("elevationGain"))
        row.avg_power = _intish(raw.get("avgPower"))
        row.training_effect_aerobic = _num(raw.get("aerobicTrainingEffect"))
        row.training_effect_anaerobic = _num(raw.get("anaerobicTrainingEffect"))
        row.hr_zone_seconds = _normalize_hr_zones(raw)
        row.splits = _normalize_splits(raw)
        await session.flush()
        raw_row.processed_at = now_local()
        written += 1
    return written


async def reparse_activity_from_raw(session: AsyncSession, raw_row: RawPayload) -> None:
    """Re-run the current parser against an activity payload already on disk —
    no Garmin call. Recovers the summary-level fields (elevation, power,
    training effect) the parser gained after this row was fetched; the
    per-activity detail fields (hr_zone_seconds, splits) stay null here since
    they come from a separate call (``fetch_activity_details``) this row never
    made. Preserves ``fetched_at``. Does not commit."""
    original_fetched_at = raw_row.fetched_at
    await ingest_activities(session, [raw_row.payload])
    raw_row.fetched_at = original_fetched_at


async def reparse_from_raw(session: AsyncSession, raw_row: RawPayload) -> None:
    """Dispatch a pending garmin raw payload back through its normal ingest path
    by the ``daily:``/``activity:`` prefix ``ingest_daily``/``ingest_activities``
    already stamp onto ``external_id``. Used by :func:`reparse_pending` (the
    nightly sweep — raw_payload_service.sweep_pending_job)."""
    external_id = raw_row.external_id or ""
    if external_id.startswith("daily:"):
        await reparse_daily_from_raw(session, raw_row)
    elif external_id.startswith("activity:"):
        await reparse_activity_from_raw(session, raw_row)
    else:
        raise ValueError(f"unrecognized garmin raw_payload external_id: {external_id!r}")


async def reparse_pending(
    session: AsyncSession,
    *,
    limit: int = raw_payload_service.REPARSE_BATCH,
    since_days: int = raw_payload_service.REPARSE_WINDOW_DAYS,
) -> int:
    """Sweep garmin raw payloads (daily metrics + activities both live under
    this one domain) still pending a normalized row. Does not commit."""
    has_normalized = or_(
        select(GarminDaily.id).where(GarminDaily.raw_payload_id == RawPayload.id).exists(),
        select(GarminActivity.id).where(GarminActivity.raw_payload_id == RawPayload.id).exists(),
    )
    return await raw_payload_service.sweep_domain(
        session,
        domain=DOMAIN,
        reparse=reparse_from_raw,
        has_normalized=has_normalized,
        limit=limit,
        since_days=since_days,
    )


def _normalize_hr_zones(raw: dict) -> Optional[list]:
    """Seconds-in-HR-zone as a compact array. Prefers the per-activity
    ``get_activity_hr_in_timezones`` detail (carries each zone's low HR boundary); falls
    back to the ``hrTimeInZone_N`` fields already on the activity summary."""
    detail = _dig(raw, "_details", "hr_zones")
    if isinstance(detail, list) and detail:
        out = [
            {
                "zone": _intish(z.get("zoneNumber")),
                "secs": _num(z.get("secsInZone")),
                "low_hr": _intish(z.get("zoneLowBoundary")),
            }
            for z in detail
            if isinstance(z, dict)
        ]
        if out:
            return out
    fallback = [
        {"zone": n, "secs": _num(raw.get(f"hrTimeInZone_{n}")), "low_hr": None}
        for n in range(1, 6)
        if raw.get(f"hrTimeInZone_{n}") is not None
    ]
    return fallback or None


def _normalize_splits(raw: dict) -> Optional[list]:
    """Per-lap splits from the ``get_activity_splits`` detail (``lapDTOs``). Only
    outdoor/interval activities carry more than one lap; strength has none."""
    laps = _dig(raw, "_details", "splits", "lapDTOs")
    if not isinstance(laps, list) or not laps:
        return None
    out = [
        {
            "index": _intish(lap.get("lapIndex")),
            "distance_m": _num(lap.get("distance")),
            "duration_s": _num(lap.get("duration")),
            "avg_hr": _intish(lap.get("averageHR")),
            "max_hr": _intish(lap.get("maxHR")),
            "avg_speed_mps": _num(lap.get("averageSpeed")),
        }
        for lap in laps
        if isinstance(lap, dict)
    ]
    return out or None


async def _enrich_activity_details(client: Any, activities: Sequence[dict]) -> None:
    """Fetch each in-window activity's detail bundle (HR zones + splits) and merge
    it under a synthetic ``_details`` key so the whole thing lands in
    ``raw_payloads`` and the normalizers can read it. Best-effort and bounded —
    only the handful of activities in the sync window. A client without the
    method (or a failing call) leaves the activity detail-less, not broken."""
    fetch = getattr(client, "fetch_activity_details", None)
    if not callable(fetch):
        return
    for act in activities:
        if not isinstance(act, dict):
            continue
        activity_id = act.get("activityId") or act.get("activityid")
        if activity_id is None:
            continue
        try:
            act["_details"] = await fetch(activity_id)
        except Exception as e:  # noqa: BLE001
            logger.warning("Garmin activity-detail fetch failed for %s: %s", activity_id, e)


def _parse_activity_start(raw: dict) -> Optional[datetime]:
    for key in ("startTimeGMT", "startTimeLocal"):
        value = raw.get(key)
        if value:
            try:
                text = str(value).replace("Z", "+00:00")
                return to_local_naive(datetime.fromisoformat(text))
            except (ValueError, TypeError):
                continue
    return None


# ── Sync orchestration ────────────────────────────────────────────────────────
@asynccontextmanager
async def pull_lock(redis: Any) -> AsyncIterator[bool]:
    """Hold the shared Garmin pull lock; yields False when another pull has it.
    Without Redis (tests, scripts) there is nobody to collide with."""
    if redis is None:
        yield True
        return
    async with scheduler_lock(redis, PULL_LOCK_ID, PULL_LOCK_TTL) as acquired:
        yield acquired


async def refresh_token_cache_alert(
    session: AsyncSession,
    client: Any,
    *,
    resolve_if_clear: bool = True,
) -> None:
    """Surface token-store failures collected by any Garmin client operation."""
    warnings = list(getattr(client, "token_warnings", None) or ())
    if warnings:
        await alerts_service.raise_alert(
            session,
            domain=DOMAIN,
            severity=Severity.WARN.value,
            message=t("alert.garmin_token_cache", error=warnings[0]),
            alert_key=TOKEN_ALERT_KEY,
        )
    elif resolve_if_clear:
        await alerts_service.resolve_by_key(session, alert_key=TOKEN_ALERT_KEY)


async def _track_metric_failures(session: AsyncSession, bundles: Sequence[dict]) -> None:
    """Count, per sub-metric, the full syncs in a row it failed in; alert past
    :data:`METRIC_FAILURE_STREAK`, clear the alert once it answers again.

    A failed sub-metric no longer erases a stored day (see
    :func:`merge_daily_bundle`), which also makes a persistent failure silent —
    the day simply never fills in. The streak lives in ``app_settings`` so it
    survives restarts."""
    failed: set[str] = set()
    answered: set[str] = set()
    for bundle in bundles:
        bad = set(bundle.get(FAILED_KEY) or ())
        failed |= bad
        answered |= {k for k in bundle if k != FAILED_KEY and k not in bad}
    answered -= failed

    setting = await session.get(AppSetting, METRIC_FAILURES_SETTING)
    streaks: dict[str, int] = dict(setting.value) if setting is not None and isinstance(setting.value, dict) else {}
    for metric in failed:
        streaks[metric] = int(streaks.get(metric, 0)) + 1
        if streaks[metric] >= METRIC_FAILURE_STREAK:
            await alerts_service.raise_alert(
                session,
                domain=DOMAIN,
                severity=Severity.WARN.value,
                message=t("alert.garmin_metric_failing", metric=metric, count=streaks[metric]),
                alert_key=METRIC_ALERT_KEY,
                entity_ref=metric,
            )
    for metric in answered:
        streaks.pop(metric, None)
        await alerts_service.resolve_by_key(
            session, alert_key=METRIC_ALERT_KEY, entity_ref=metric
        )
    if setting is None:
        session.add(AppSetting(key=METRIC_FAILURES_SETTING, value=streaks))
    else:
        setting.value = streaks
    await session.flush()


async def sync(
    session: AsyncSession,
    client: Any,
    *,
    days: int = 2,
    on_date: Optional[date_type] = None,
) -> dict:
    """Sync the last ``days`` days of daily metrics + that window's activities.
    Default is 2 (yesterday + today) for routine polling; pass a larger value
    for backfill. Catches auth/MFA/throttle failures and raises a critical
    ``warn`` alert instead of bubbling them. Does not commit."""
    today = on_date or now_local().date()
    start = today - timedelta(days=days - 1)
    summary = {"days": 0, "activities": 0, "error": None}
    daily_payloads: list[tuple[date_type, dict]] = []
    activities: Optional[Sequence[dict]] = None
    auth_error: Optional[GarminAuthError] = None

    # Finish the complete vendor-I/O phase before ingesting anything. Weight
    # ingestion participates in the outbound outbox advisory lock; interleaving
    # it with later Garmin calls would hold that DB lock across network latency
    # and could make an otherwise-local save/delete time out.
    try:
        for offset in range(days):
            day = start + timedelta(days=offset)
            raw = await client.fetch_daily(day)
            daily_payloads.append((day, raw))

        activities = await client.fetch_activities(start, today)
        await _enrich_activity_details(client, activities)
    except GarminAuthError as e:  # MFA and throttling are subclasses
        auth_error = e

    # Preserve the previous partial-progress contract for handled auth failures:
    # days fetched before MFA/throttling are still ingested and committed by the
    # caller, but there are no remaining vendor awaits after this point.
    for day, raw in daily_payloads:
        await ingest_daily(session, day, raw)
        summary["days"] += 1
    if daily_payloads:
        await _track_metric_failures(session, [raw for _, raw in daily_payloads])
    if activities is not None:
        summary["activities"] = await ingest_activities(session, activities)

    if auth_error is None:
        await alerts_service.resolve_by_key(session, alert_key=AUTH_ALERT_KEY)
    else:
        e = auth_error
        if isinstance(e, GarminMFARequired):
            summary["error"], message = "mfa", t("alert.garmin_mfa")
        elif isinstance(e, GarminLoginThrottled):
            summary["error"], message = "throttled", t("alert.garmin_login_throttled")
        else:
            summary["error"] = "auth"
            message = t("alert.garmin_auth_fail", error=str(e))
        await alerts_service.raise_alert(
            session,
            domain=DOMAIN,
            severity=Severity.WARN.value,
            message=message,
            alert_key=AUTH_ALERT_KEY,
        )

    # A token store that can't be written is silent until the day it isn't: the
    # session keeps working in memory, then every poll after the next restart
    # logs in again. Surface it while it's still only a warning.
    await refresh_token_cache_alert(session, client)
    return summary


# ── Light pulse (N3) ──────────────────────────────────────────────────────────
# Outside the active hours on the settings card the pulse doesn't run: nothing it
# reads (steps, active calories, intensity minutes) moves while he's asleep, and
# every skipped poll is one fewer chance to spend a login on a night nobody reads.


async def pulse(
    session: AsyncSession, client: Any, *, on_date: Optional[date_type] = None
) -> dict:
    """Today's summary only — one upstream call, merged into the day's bundle.

    The merge is the whole trick: :func:`ingest_daily` lays the fresh summary over
    the stored raw bundle and re-ingests the *whole* bundle, so last night's
    sleep and HRV survive a mid-day poll.

    An empty response is treated as no data rather than as "the day has no
    summary" — same reason. Auth failures are caught and logged, never alerted:
    the 4×/day sync owns that alert, and a job running every quarter hour would
    flap it. Does not commit.
    """
    day = on_date or now_local().date()
    out: dict = {"steps": None, "error": None}
    try:
        fresh = await client.fetch_summary(day)
    except GarminAuthError as e:
        logger.warning("Garmin pulse skipped: %s", e)
        out["error"] = "throttled" if isinstance(e, GarminLoginThrottled) else "auth"
        return out
    if not fresh:
        out["error"] = "empty"
        return out

    row = await ingest_daily(session, day, {"summary": fresh})
    out["steps"] = row.steps
    return out


async def pulse_now(session_factory, redis=None) -> None:
    """One pulse right now, whatever the settings card says about the interval —
    for a message that is about to quote today's numbers. No-ops when Garmin isn't
    configured or another pull holds the lock (that pull stores fresher data)."""
    from vitals.integrations.garmin_client import GarminClient

    client = GarminClient.from_config(redis=redis)
    if not client.is_configured:
        return
    async with pull_lock(redis) as acquired:
        if not acquired:
            logger.info("Garmin pulse skipped: another pull is running")
            return
        async with session_factory() as session:
            await pulse(session, client)
            await session.commit()


def watch_synced_at(raw: Any) -> Optional[datetime]:
    """When the watch last handed its data to Garmin Connect (local wall clock).

    Garmin only knows what the phone has uploaded, so today's numbers are as old
    as this moment, not as old as our last pull. Present on the current day's
    summary only; past days come back without it."""
    value = _dig(raw, "summary", "lastSyncTimestampGMT")
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        return to_local_naive(datetime.fromisoformat(value.strip().replace("Z", "+00:00")))
    except ValueError:
        return None


async def last_watch_sync(session: AsyncSession, row: Optional[GarminDaily]) -> Optional[datetime]:
    """:func:`watch_synced_at` for a stored day row."""
    if row is None or row.raw_payload_id is None:
        return None
    raw_row = await session.get(RawPayload, row.raw_payload_id)
    return watch_synced_at(raw_row.payload) if raw_row is not None else None


async def pulse_job(session_factory, redis=None) -> None:
    """The light pulse on its own interval (both from the settings card).

    Cheap by construction, but it still opens a Garmin session — which is safe
    only because the credential-login breaker rations logins. No-ops when Garmin
    isn't configured, when the pulse is switched off, or outside active hours.

    The active-hours check is here rather than in the trigger because APScheduler
    intervals have no concept of a window, and because a saved setting must apply
    to the *next* tick without touching the job."""
    from vitals.services.proactive import prefs

    async with session_factory() as session:
        settings = await prefs.get_prefs(session)
    if not settings["pulse_seconds"]:
        return
    if not settings["pulse_start_hour"] <= now_local().hour < settings["pulse_end_hour"]:
        return
    await pulse_now(session_factory, redis)


# ── Health Auto Export (backup channel) ───────────────────────────────────────
# Map Health Auto Export metric names → the daily column they populate, with the
# unit conversion needed (HAE reports minutes for sleep, count for steps, etc.).
# Metric name → (column, how a day's points combine, unit scale to the column's
# unit). A dump can hold one point per day or one per minute: totals (steps,
# energy, sleep) add up, rates (heart rate, HRV, SpO2) average.
_HAE_METRIC_MAP: dict[str, tuple[str, str]] = {
    "step_count": ("steps", "sum"),
    "active_energy": ("active_calories", "sum"),
    "basal_energy_burned": ("bmr_calories", "sum"),
    "resting_heart_rate": ("resting_hr", "mean"),
    "heart_rate_variability": ("hrv_avg", "mean"),
    "respiratory_rate": ("avg_respiration", "mean"),
    "blood_oxygen_saturation": ("spo2_avg", "mean"),
    "sleep_analysis": ("sleep_seconds", "sum"),
}
_HAE_INT_COLUMNS = {"steps", "active_calories", "bmr_calories", "resting_hr", "sleep_seconds"}
_KJ_PER_KCAL = 4.184


def _hae_point_value(name: str, units: Optional[str], point: dict) -> Optional[float]:
    """One point's value in the column's unit, or None when it has none."""
    qty = point.get("qty")
    if name == "sleep_analysis" and qty is None:
        # Newer sleep exports carry the night's parts instead of a qty.
        qty = point.get("totalSleep") if point.get("totalSleep") is not None else point.get("asleep")
    value = _num(qty)
    if value is None:
        return None
    unit = (units or "").strip().lower()
    if name in ("active_energy", "basal_energy_burned") and unit == "kj":
        value /= _KJ_PER_KCAL
    if name == "sleep_analysis":
        value *= 60 if unit in ("min", "mins", "minutes") else 3600  # → seconds
    if name == "blood_oxygen_saturation" and value <= 1:
        value *= 100  # a fraction rather than a percentage
    return value


def _hae_daily_fields(metrics: list) -> dict[date_type, dict]:
    sums: dict[date_type, dict[str, list[float]]] = {}
    for metric in metrics:
        name = (metric or {}).get("name")
        mapping = _HAE_METRIC_MAP.get(name)
        if not mapping:
            continue
        column, _ = mapping
        for point in metric.get("data") or []:
            day = _parse_hae_date((point or {}).get("date"))
            if day is None:
                continue
            value = _hae_point_value(name, metric.get("units"), point)
            if value is not None:
                sums.setdefault(day, {}).setdefault(column, []).append(value)
    how = {column: combine for column, combine in _HAE_METRIC_MAP.values()}
    out: dict[date_type, dict] = {}
    for day, columns in sums.items():
        fields = {}
        for column, values in columns.items():
            total = sum(values) if how[column] == "sum" else statistics.fmean(values)
            fields[column] = round(total) if column in _HAE_INT_COLUMNS else round(total, 2)
        out[day] = fields
    return out


async def ingest_health_auto_export(session: AsyncSession, payload: dict) -> dict:
    """Ingest a Health Auto Export JSON dump into ``garmin_daily`` rows.

    The upload is kept raw exactly as sent (every metric, known or not), so a
    better parser can re-read it later. It is a backup channel: on a day Garmin
    already wrote, it only fills what Garmin left empty and the day stays
    Garmin's. Tolerant of the documented shape
    ``{"data": {"metrics": [{name, units, data: [{date, qty}]}]}}``."""
    import hashlib
    import json

    metrics = _dig(payload, "data", "metrics") or payload.get("metrics") or []
    by_date = _hae_daily_fields(metrics)
    digest = hashlib.sha256(
        json.dumps(payload, sort_keys=True, default=str).encode()
    ).hexdigest()[:32]
    raw_row = await raw_payload_service.upsert_raw_payload(
        session,
        domain=DOMAIN,
        source=Source.HEALTH_AUTO_EXPORT.value,
        external_id=f"hae:upload:{digest}",
        payload=payload,
    )

    written = 0
    for day, fields in sorted(by_date.items()):
        row = await get_daily(session, day)
        if row is None:
            row = GarminDaily(date=day, domain=DOMAIN, source=Source.HEALTH_AUTO_EXPORT.value)
            session.add(row)
        backup_owns_day = row.source == Source.HEALTH_AUTO_EXPORT.value
        if backup_owns_day:
            row.raw_payload_id = raw_row.id
        for key, value in fields.items():
            if backup_owns_day or getattr(row, key) is None:
                setattr(row, key, value)
        await session.flush()
        written += 1
    raw_row.processed_at = now_local()

    return {"dates": written}


def _parse_hae_date(value: Any) -> Optional[date_type]:
    if not value:
        return None
    text = str(value)
    # HAE dates look like "2026-06-10 00:00:00 +0000" — take the date prefix.
    try:
        return date_type.fromisoformat(text[:10])
    except ValueError:
        return None


# ── Reads / advice ────────────────────────────────────────────────────────────
def recovery_advice(daily: Optional[GarminDaily]) -> Optional[str]:
    """Passive recovery hint for the training block, or None when recovery is fine."""
    if daily is None:
        return None
    notes: list[str] = []
    if daily.sleep_score is not None and daily.sleep_score < SLEEP_SCORE_FLOOR:
        notes.append(t("alert.recovery_sleep", score=daily.sleep_score))
    if daily.body_battery_high is not None and daily.body_battery_high < BODY_BATTERY_FLOOR:
        notes.append(t("alert.recovery_battery", value=daily.body_battery_high))
    if daily.spo2_lowest is not None and daily.spo2_lowest < SPO2_FLOOR:
        notes.append(t("alert.recovery_spo2", value=daily.spo2_lowest))
    if daily.breathing_disruption and daily.breathing_disruption != "NONE":
        notes.append(t("alert.recovery_breathing"))
    if not notes:
        return None
    return t("alert.recovery_prefix") + ", ".join(notes) + t("alert.recovery_suffix")


async def list_daily(
    session: AsyncSession, *, limit: int = 30
) -> Sequence[GarminDaily]:
    result = await session.execute(
        select(GarminDaily).order_by(GarminDaily.date.desc()).limit(limit)
    )
    return result.scalars().all()


# The corridor a recovery metric is read against: which column it lives in and
# which way is better (1: higher, -1: lower).
NORM_METRICS: dict[str, tuple[str, int]] = {
    "sleep": ("sleep_score", 1),
    "hrv": ("hrv_avg", 1),
    "rhr": ("resting_hr", -1),
    "stress": ("avg_stress", -1),
    "steps": ("steps", 1),
    "bb": ("body_battery_high", 1),
}
NORM_WINDOW_DAYS = 60
NORM_MIN_DAYS = 14


def norms_from(
    rows: Sequence[Any],
    today: date_type,
    *,
    window: int = NORM_WINDOW_DAYS,
    minimum: int = NORM_MIN_DAYS,
) -> dict[str, dict[str, Any]]:
    """His own corridor per metric: the mean of the days *before* today, give or
    take one standard deviation.

    Strictly before, so the day being judged never moves its own yardstick. A
    metric with fewer than ``minimum`` readings in the window gets no corridor at
    all — the caller shows the value bare rather than against a made-up range.
    Each entry also says how many days it was computed from.
    """
    norms: dict[str, dict[str, Any]] = {}
    past = [r for r in rows if 0 < (today - r.date).days <= window]
    for key, (column, better) in NORM_METRICS.items():
        values = [v for v in (getattr(r, column, None) for r in past) if v is not None]
        if len(values) < minimum:
            continue
        mean = statistics.fmean(values)
        spread = statistics.pstdev(values)
        norms[key] = {
            "lo": round(mean - spread, 1),
            "hi": round(mean + spread, 1),
            "better": better,
            "days": len(values),
        }
    return norms


async def personal_norms(
    session: AsyncSession,
    today: date_type,
    *,
    window: int = NORM_WINDOW_DAYS,
    minimum: int = NORM_MIN_DAYS,
) -> dict[str, dict[str, Any]]:
    """``norms_from`` over the stored days of the window before ``today``."""
    rows = await list_daily_between(session, today - timedelta(days=window), today - timedelta(days=1))
    return norms_from(rows, today, window=window, minimum=minimum)


async def list_daily_between(
    session: AsyncSession, start: date_type, end: date_type
) -> Sequence[GarminDaily]:
    """Every day in a date range, chronological. ``list_daily`` counts backwards
    from the newest row, which answers "the last N days I have" — not "the days
    between these two dates", the question every period report actually asks."""
    result = await session.execute(
        select(GarminDaily)
        .where(GarminDaily.date >= start, GarminDaily.date <= end)
        .order_by(GarminDaily.date)
    )
    return result.scalars().all()


async def list_nights(
    session: AsyncSession, *, limit: int = 60
) -> Sequence[GarminDaily]:
    """Days with a recorded sleep session, newest first — the Sleep tab's feed.
    Unlike ``list_daily``, a day synced with no sleep data (steps/HR only) is
    excluded rather than showing up as a noise row in the night list."""
    result = await session.execute(
        select(GarminDaily)
        .where(GarminDaily.sleep_seconds.is_not(None))
        .order_by(GarminDaily.date.desc())
        .limit(limit)
    )
    return result.scalars().all()


async def list_activities(
    session: AsyncSession, *, limit: int = 20
) -> Sequence[GarminActivity]:
    result = await session.execute(
        select(GarminActivity).order_by(GarminActivity.date.desc(), GarminActivity.start_time.desc()).limit(limit)
    )
    return result.scalars().all()


async def list_intraday(
    session: AsyncSession,
    *,
    start: Optional[date_type] = None,
    end: Optional[date_type] = None,
    series_types: Optional[Sequence[str]] = None,
    limit: Optional[int] = None,
) -> Sequence[GarminIntraday]:
    """Intraday samples over a date window, oldest first (a curve reads in time
    order). A day holds ~480 samples per series, so callers cap the window."""
    stmt = select(GarminIntraday)
    if start is not None:
        stmt = stmt.where(GarminIntraday.date >= start)
    if end is not None:
        stmt = stmt.where(GarminIntraday.date <= end)
    if series_types:
        stmt = stmt.where(GarminIntraday.series_type.in_(list(series_types)))
    stmt = stmt.order_by(GarminIntraday.ts, GarminIntraday.series_type)
    if limit is not None:
        stmt = stmt.limit(limit)
    result = await session.execute(stmt)
    return result.scalars().all()


async def intraday_series_map(
    session: AsyncSession,
    on_date: date_type,
    *,
    series_types: Optional[Sequence[str]] = None,
) -> dict[str, list[dict]]:
    """One day's curves as ``{series_type: [{"ts", "value"}, …]}`` — the shape the
    dashboard chart and the MCP tool both consume. Series with no samples are
    absent rather than empty, so a caller can just check for the key."""
    rows = await list_intraday(session, start=on_date, end=on_date, series_types=series_types)
    out: dict[str, list[dict]] = {}
    for row in rows:
        out.setdefault(row.series_type, []).append(
            {"ts": row.ts.isoformat(), "value": row.value}
        )
    return out


# What has to be on a row before it counts as a day the watch reported. The
# sync writes a row the moment the date turns, and at half past midnight every
# one of these is still null — a placeholder, not a day. Returned as "the latest
# day" it turned /garmin and /today into a screen of dashes while yesterday's
# complete row sat one place behind it.
_REPORTED_DAILY_COLS = (
    GarminDaily.sleep_score,
    GarminDaily.sleep_seconds,
    GarminDaily.resting_hr,
    GarminDaily.hrv_avg,
    GarminDaily.body_battery_high,
    GarminDaily.avg_stress,
    GarminDaily.steps,
    GarminDaily.active_calories,
)


async def latest_daily(
    session: AsyncSession, *, before_or_on: Optional[date_type] = None
) -> Optional[GarminDaily]:
    """The newest day that actually carries numbers, not merely the newest row.

    Every caller is a screen or a message that reads the row's metrics, so an
    empty placeholder is never the answer any of them wants — including the
    silence nudge, for which a row with nothing on it is exactly the silence it
    is looking for. The placeholder is still stored and still shows up in the
    history list; it just stops being "the latest day".
    """
    stmt = select(GarminDaily).where(or_(*(col.is_not(None) for col in _REPORTED_DAILY_COLS)))
    if before_or_on is not None:
        stmt = stmt.where(GarminDaily.date <= before_or_on)
    stmt = stmt.order_by(GarminDaily.date.desc()).limit(1)
    result = await session.execute(stmt)
    return result.scalars().first()


async def adjacent_night_dates(
    session: AsyncSession, on_date: date_type
) -> tuple[Optional[date_type], Optional[date_type]]:
    """The nearest earlier/later dates that also have a recorded sleep session —
    feeds the night page's ‹ previous / next › links. Either side is ``None``
    when there's no such neighbour."""
    prev_result = await session.execute(
        select(GarminDaily.date)
        .where(GarminDaily.sleep_seconds.is_not(None), GarminDaily.date < on_date)
        .order_by(GarminDaily.date.desc())
        .limit(1)
    )
    next_result = await session.execute(
        select(GarminDaily.date)
        .where(GarminDaily.sleep_seconds.is_not(None), GarminDaily.date > on_date)
        .order_by(GarminDaily.date.asc())
        .limit(1)
    )
    return prev_result.scalar(), next_result.scalar()


async def daily_count(session: AsyncSession) -> int:
    """Count days with at least one real metric (excludes ghost rows from initial sync)."""
    from sqlalchemy import or_
    result = await session.execute(
        select(func.count()).select_from(GarminDaily).where(
            or_(
                GarminDaily.sleep_score.is_not(None),
                GarminDaily.resting_hr.is_not(None),
                GarminDaily.hrv_avg.is_not(None),
            )
        )
    )
    return int(result.scalar() or 0)


# ── Scheduler job ─────────────────────────────────────────────────────────────
async def sync_job(session_factory, redis=None, *, days: int = 2) -> Optional[dict]:
    """Garmin poll (registered in vitals/scheduler/jobs.py). No-ops cleanly when
    Garmin isn't configured — returns None in that case, else the sync summary
    (the MCP ``sync_garmin`` tool reports it back to the model). Runs under the
    shared pull lock; while another pull holds it the summary's ``error`` is
    :data:`SYNC_BUSY` and nothing is fetched."""
    from vitals.integrations.garmin_client import GarminClient

    client = GarminClient.from_config(redis=redis)
    if not client.is_configured:
        return None
    async with pull_lock(redis) as acquired:
        if not acquired:
            logger.info("Garmin sync skipped: another pull is running")
            return {"days": 0, "activities": 0, "error": SYNC_BUSY}
        async with session_factory() as session:
            from vitals.services.language_service import get_language
            from vitals.i18n import current_lang
            lang = await get_language(session, redis)
            current_lang.set(lang)

            summary = await sync(session, client, days=days)
            await session.commit()
            if redis is not None and summary.get("error") is None:
                import time
                await redis.set("sync:last_success:garmin", str(int(time.time())))
            return summary
