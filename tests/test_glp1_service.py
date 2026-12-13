"""GLP-1 service tests — injections, dose phases (auto-close), side effects,
plateau detection, and the weight-chart phase overlay link."""
from __future__ import annotations

from datetime import date, timedelta
from types import SimpleNamespace

import pytest

from vitals.enums import Drug, InjectionSite, Severity
from vitals.services import alerts_service, glp1_service, weight_service



# ── Injections ────────────────────────────────────────────────────────────────
async def test_log_and_list_injection(db_session):
    inj = await glp1_service.log_injection(
        db_session,
        on_date=date(2026, 6, 1),
        drug=Drug.SEMAGLUTIDE.value,
        dose_mg=0.25,
        site=InjectionSite.ABDOMEN_LEFT.value,
    )
    await db_session.commit()
    assert inj.id is not None
    rows = await glp1_service.list_injections(db_session)
    assert len(rows) == 1
    assert rows[0].drug == "semaglutide"
    last = await glp1_service.last_injection(db_session)
    assert last.site == "abdomen_left"


def test_site_frequency_counts_by_site():
    """Pure logic feeding the rotation mini-map (I1) — no DB needed."""
    rows = [
        SimpleNamespace(site=InjectionSite.ABDOMEN_LEFT.value),
        SimpleNamespace(site=InjectionSite.ABDOMEN_LEFT.value),
        SimpleNamespace(site=InjectionSite.THIGH_RIGHT.value),
        SimpleNamespace(site=None),  # logged without a site — must not crash/count
    ]
    counts = glp1_service.site_frequency(rows)
    assert counts == {"abdomen_left": 2, "thigh_right": 1}


def test_site_frequency_empty_when_no_injections():
    assert glp1_service.site_frequency([]) == {}


async def test_update_and_delete_injection(db_session):
    inj = await glp1_service.log_injection(
        db_session, on_date=date(2026, 6, 1), drug=Drug.SEMAGLUTIDE.value, dose_mg=0.25
    )
    await db_session.commit()

    await glp1_service.update_injection(
        db_session, inj.id, on_date=date(2026, 6, 2), drug=Drug.TIRZEPATIDE.value, dose_mg=2.5
    )
    await db_session.commit()
    await db_session.refresh(inj)
    assert inj.drug == "tirzepatide"
    assert inj.dose_mg == 2.5

    assert await glp1_service.delete_injection(db_session, inj.id) is True
    await db_session.commit()
    assert len(await glp1_service.list_injections(db_session)) == 0


async def test_log_and_update_injection_coordinates(db_session):
    inj = await glp1_service.log_injection(
        db_session,
        on_date=date(2026, 6, 1),
        drug=Drug.TIRZEPATIDE.value,
        dose_mg=5.0,
        site=InjectionSite.ABDOMEN_LEFT.value,
        site_x=0.31234,
        site_y=0.67891,
    )
    await db_session.commit()
    assert inj.site == "abdomen_left"
    assert inj.site_x == 0.3123
    assert inj.site_y == 0.6789

    # Updating coordinates updates both; clearing site clears coordinates.
    await glp1_service.update_injection(
        db_session,
        inj.id,
        on_date=date(2026, 6, 1),
        drug=Drug.TIRZEPATIDE.value,
        dose_mg=5.0,
        site=InjectionSite.ABDOMEN_RIGHT.value,
        site_x=0.72,
        site_y=0.41,
    )
    await db_session.commit()
    await db_session.refresh(inj)
    assert inj.site == "abdomen_right"
    assert inj.site_x == 0.72
    assert inj.site_y == 0.41

    # Reject half-pairs, out-of-range values, and coords without a site.
    for kwargs in (
        {"site": "abdomen_left", "site_x": 0.3},
        {"site": "abdomen_left", "site_y": 0.3},
        {"site": "abdomen_left", "site_x": 1.2, "site_y": 0.5},
        {"site": "abdomen_left", "site_x": -0.1, "site_y": 0.5},
        {"site": None, "site_x": 0.3, "site_y": 0.5},
    ):
        with pytest.raises(ValueError):
            await glp1_service.log_injection(
                db_session,
                on_date=date(2026, 6, 2),
                drug=Drug.TIRZEPATIDE.value,
                dose_mg=5.0,
                **kwargs,
            )


# ── Dose phases ───────────────────────────────────────────────────────────────
async def test_open_phase_closes_previous(db_session):
    """A second open-ended phase closes the first the day before it starts."""
    p1 = await glp1_service.add_dose_phase(
        db_session, start_date=date(2026, 5, 1), drug=Drug.SEMAGLUTIDE.value, dose_mg=0.25
    )
    await db_session.commit()
    assert p1.end_date is None

    p2 = await glp1_service.add_dose_phase(
        db_session, start_date=date(2026, 6, 1), drug=Drug.SEMAGLUTIDE.value, dose_mg=0.5
    )
    await db_session.commit()

    await db_session.refresh(p1)
    assert p1.end_date == date(2026, 5, 31)
    assert p2.end_date is None

    active = await glp1_service.active_dose_phase(db_session, on_date=date(2026, 6, 15))
    assert active.id == p2.id
    assert active.dose_mg == 0.5


async def test_dose_phase_overlays(db_session):
    await glp1_service.add_dose_phase(
        db_session,
        start_date=date(2026, 5, 1),
        end_date=date(2026, 5, 31),
        drug=Drug.SEMAGLUTIDE.value,
        dose_mg=0.25,
    )
    await db_session.commit()
    overlays = await glp1_service.dose_phase_overlays(db_session)
    assert overlays[0]["start"] == "2026-05-01"
    assert overlays[0]["end"] == "2026-05-31"
    assert "0.25" in overlays[0]["label"]


# ── Side effects ──────────────────────────────────────────────────────────────
async def test_side_effect_crud(db_session):
    se = await glp1_service.log_side_effect(
        db_session, on_date=date(2026, 6, 1), effect_type="Тошнота", severity=3
    )
    await db_session.commit()
    rows = await glp1_service.list_side_effects(db_session)
    assert len(rows) == 1 and rows[0].severity == 3

    assert await glp1_service.delete_side_effect(db_session, se.id) is True
    await db_session.commit()
    assert len(await glp1_service.list_side_effects(db_session)) == 0


# ── Plateau detection ─────────────────────────────────────────────────────────
async def _seed_phase_and_weights(db_session, weights_by_offset, *, start=date(2026, 5, 1)):
    await glp1_service.add_dose_phase(
        db_session, start_date=start, drug=Drug.SEMAGLUTIDE.value, dose_mg=0.5
    )
    for offset, kg in weights_by_offset:
        await weight_service.log_weight(db_session, on_date=start + timedelta(days=offset), weight_kg=kg)
    await db_session.commit()


async def test_no_plateau_before_min_days(db_session):
    start = date(2026, 5, 1)
    await _seed_phase_and_weights(db_session, [(0, 88.0), (5, 88.0)], start=start)
    # Only 5 days in → below PLATEAU_MIN_DAYS, no verdict.
    result = await glp1_service.evaluate_plateau(db_session, on_date=start + timedelta(days=5))
    assert result is None


async def test_plateau_detected_when_flat(db_session):
    start = date(2026, 5, 1)
    await _seed_phase_and_weights(
        db_session, [(0, 88.0), (7, 88.05), (14, 87.95), (18, 88.0)], start=start
    )
    today = start + timedelta(days=18)
    result = await glp1_service.evaluate_plateau(db_session, on_date=today)
    assert result is not None
    assert result["drug"] == "semaglutide"
    assert result["days_on_dose"] == 18


async def test_no_plateau_when_losing(db_session):
    start = date(2026, 5, 1)
    await _seed_phase_and_weights(
        db_session, [(0, 90.0), (7, 88.5), (14, 87.0), (18, 86.0)], start=start
    )
    today = start + timedelta(days=18)
    result = await glp1_service.evaluate_plateau(db_session, on_date=today)
    assert result is None


async def test_plateau_judged_on_recent_window_not_whole_phase(db_session):
    """Six-month phase: fast loss for ~18 weeks, then flat for the last ~4 weeks.
    The whole-phase slope still reads as losing and hides the stall; the verdict
    must come from the last PLATEAU_WINDOW_DAYS only."""
    start = date(2026, 5, 24)
    today = start + timedelta(days=180)
    early = [(off, 110.0 - off / 7 * 1.0) for off in range(0, 127, 7)]
    recent = [(off, 92.0) for off in (140, 147, 154, 161, 168, 175, 180)]
    await _seed_phase_and_weights(db_session, early + recent, start=start)
    result = await glp1_service.evaluate_plateau(db_session, on_date=today)
    assert result is not None
    assert result["slope_per_week"] >= glp1_service.PLATEAU_SLOPE_THRESHOLD
    assert result["days_on_dose"] == 180
    assert result["window_start"] == (today - timedelta(days=27)).isoformat()
    assert result["weigh_ins"] == 5
    # "N days without progress" is the measured window, not six months on dose.
    assert result["window_days"] == 28


async def test_steady_loss_in_recent_window_is_not_a_plateau(db_session):
    start = date(2026, 5, 24)
    today = start + timedelta(days=180)
    steady = [(off, 110.0 - off * 0.07) for off in range(0, 181, 7)]
    await _seed_phase_and_weights(db_session, steady, start=start)
    result = await glp1_service.evaluate_plateau(db_session, on_date=today)
    assert result is None


async def test_plateau_needs_two_weigh_ins_inside_the_window(db_session):
    start = date(2026, 5, 24)
    today = start + timedelta(days=180)
    # Plenty of history, but only one weigh-in inside the last 28 days.
    history = [(off, 110.0 - off * 0.07) for off in range(0, 150, 7)]
    await _seed_phase_and_weights(db_session, history + [(170, 92.0)], start=start)
    result = await glp1_service.evaluate_plateau(db_session, on_date=today)
    assert result is None


async def test_refresh_plateau_raises_and_resolves(db_session):
    start = date(2026, 5, 1)
    await _seed_phase_and_weights(
        db_session, [(0, 88.0), (7, 88.0), (14, 88.0), (18, 88.0)], start=start
    )
    today = start + timedelta(days=18)

    alert = await glp1_service.refresh_plateau_alert(db_session, on_date=today)
    await db_session.commit()
    assert alert is not None
    # A plateau is an interpretation of the trend, not a failure — the quiet
    # ``note`` tone, and it must never be treated as blocking.
    assert alert.severity == Severity.NOTE.value
    assert alerts_service.is_blocking(alert.severity) is False

    active = await alerts_service.list_active(db_session, domain="glp1")
    assert any(a.alert_key == glp1_service.PLATEAU_ALERT_KEY for a in active)

    # Now add strong loss → plateau clears.
    await weight_service.log_weight(db_session, on_date=today, weight_kg=84.0)
    await db_session.commit()
    await glp1_service.refresh_plateau_alert(db_session, on_date=today)
    await db_session.commit()
    active = await alerts_service.list_active(db_session, domain="glp1")
    assert not any(a.alert_key == glp1_service.PLATEAU_ALERT_KEY for a in active)


# ── Weight chart overlay link ─────────────────────────────────────────────────
async def test_weight_chart_series_includes_glp1_phases(db_session):
    await glp1_service.add_dose_phase(
        db_session,
        start_date=date(2026, 5, 1),
        end_date=date(2026, 5, 31),
        drug=Drug.SEMAGLUTIDE.value,
        dose_mg=0.25,
    )
    await db_session.commit()
    series = await weight_service.chart_series(db_session)
    assert "phases" in series
    assert len(series["phases"]) == 1
    assert series["phases"][0]["start"] == "2026-05-01"
    assert series["phases"][0]["drug"] == "semaglutide"
    assert series["phases"][0]["dose_mg"] == 0.25


# ── Write-path input validation ───────────────────────────────────────────────
async def test_log_injection_rejects_nonpositive_dose(db_session):
    """A hallucinated non-positive dose from an MCP call is rejected cleanly at the
    service boundary, not left to surface as a raw DB IntegrityError."""
    with pytest.raises(ValueError):
        await glp1_service.log_injection(
            db_session, on_date=date(2026, 6, 1),
            drug=Drug.SEMAGLUTIDE.value, dose_mg=0,
        )
    with pytest.raises(ValueError):
        await glp1_service.log_injection(
            db_session, on_date=date(2026, 6, 1),
            drug=Drug.SEMAGLUTIDE.value, dose_mg=-5,
        )


async def test_log_injection_rejects_unknown_site(db_session):
    """A garbage injection site (not an InjectionSite) is rejected so it can't
    pollute the body-map rotation data."""
    with pytest.raises(ValueError):
        await glp1_service.log_injection(
            db_session, on_date=date(2026, 6, 1),
            drug=Drug.SEMAGLUTIDE.value, dose_mg=0.25, site="left_earlobe",
        )


async def test_update_injection_runs_conflict_engine(db_session):
    """Editing an injection is gated by the conflict engine just like logging one:
    a block rule with no override raises ConflictBlocked (regression for the update
    path that previously skipped enforce())."""
    from vitals.enums import Domain, RuleType
    from vitals.models.conflict_rule import ConflictRule
    from vitals.services.conflict_engine import ConflictBlocked

    inj = await glp1_service.log_injection(
        db_session, on_date=date(2026, 6, 1),
        drug=Drug.SEMAGLUTIDE.value, dose_mg=0.25,
    )
    await db_session.commit()

    # A self-referential block rule on glp1: any proposed injection state fires it.
    db_session.add(ConflictRule(
        rule_type=RuleType.HARD_BLOCK.value,
        domain_a=Domain.GLP1.value, condition_a={},
        domain_b=Domain.GLP1.value, condition_b={},
        severity=Severity.BLOCK.value, message="test block",
    ))
    await db_session.commit()

    with pytest.raises(ConflictBlocked):
        await glp1_service.update_injection(
            db_session, inj.id, on_date=date(2026, 6, 2),
            drug=Drug.TIRZEPATIDE.value, dose_mg=2.5,
        )


async def test_collect_cycle_overdue_when_last_injection_over_7_days_ago(db_session):
    """When the last injection was 10 days ago, daysToNext is -3 (not
    clamped to 0) and overdue is True."""
    today = date(2026, 6, 15)
    await glp1_service.log_injection(
        db_session,
        on_date=today - timedelta(days=10),
        drug=Drug.SEMAGLUTIDE.value,
        dose_mg=0.5,
    )
    await db_session.commit()

    data = await glp1_service.collect(db_session, on_date=today)
    assert data["cycle"]["daysToNext"] == -3
    assert data["cycle"]["overdue"] is True

