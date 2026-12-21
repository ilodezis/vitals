"""Settings API router under ``/api/v1/settings``.

All reads and writes for configuration, credentials, integrations, modules,
proactive schedules, and data portability.

CRITICAL SECURITY RULE:
Secrets (API keys, passwords, client secrets) MUST NEVER be returned in GET
responses or mutation returns.
"""
from __future__ import annotations

import asyncio
from datetime import date
import json
import logging
import os
import signal
from typing import Any, Optional

from fastapi import Depends, File, HTTPException, Query, Request, Response, UploadFile, status
from fastapi.responses import JSONResponse
from redis.asyncio import Redis
from sqlalchemy.ext.asyncio import AsyncSession

from vitals.config import load_config
from vitals.i18n import t
from vitals.integrations.garmin_client import login_breaker_state
from vitals.services import (
    data_portability_service,
    garmin_weight_service,
    language_service,
    modules_service,
    passkey_service,
    profile_store,
    twofa_service,
)
from vitals.services.modules_service import ModuleToggleError
from vitals.services.proactive import day_plan, prefs
from vitals.utils.passwords import hash_password
from vitals.utils.timeutils import today_local
from web.api.errors import ApiRouter
from web.api.schemas.errors import InvalidBody
from web.api.schemas.settings import (
    AiSettings,
    AiUpdate,
    GarminSettings,
    GarminUpdate,
    GarminWeightToggleUpdate,
    HevySettings,
    HevyUpdate,
    ImportResult,
    LanguageSettings,
    LanguageUpdate,
    McpSettings,
    McpUpdate,
    ModuleInfo,
    ModulesSettings,
    ModuleToggleUpdate,
    NutritionGoalsSettings,
    NutritionGoalsUpdate,
    PasskeyItem,
    PasskeyRegistrationUpdate,
    PasswordChangeUpdate,
    ProfileSettings,
    ProfileUpdate,
    ProactiveSettings,
    ProactiveUpdate,
    SaveResponse,
    SecuritySettings,
    SettingsView,
    StatusResponse,
    TwoFaCodeUpdate,
    TwoFaStartResponse,
)
from web.auth import (
    authenticate,
    clear_passkey_ceremony_cookie,
    create_session,
    passkey_rp,
    set_passkey_ceremony_cookie,
    set_session_cookie,
)
from web.config import PASSKEY_CEREMONY_COOKIE, get_web_config
from web.deps import get_redis, get_session, require_auth
from web.ratelimit import rate_limit
from web.services import profile_settings
from web.services.env_writer import read_key, write_keys
from web.uploads import JSON_EXTS, VCF_MAX_BYTES, read_capped, validate_extension

logger = logging.getLogger(__name__)

router = ApiRouter(prefix="/settings", tags=["settings"], dependencies=[Depends(require_auth)])


_SENTINEL = "••••••••"  # what we show in place of a real secret


def _is_sentinel(value: str) -> bool:
    return value.strip() == _SENTINEL


def _garmin_credentials() -> tuple[str, str]:
    """Return the persisted Garmin credentials without ever logging them."""
    return (
        read_key("VITALS_GARMIN_EMAIL").strip(),
        read_key("VITALS_GARMIN_PASSWORD").strip(),
    )


def _activate_garmin_credentials(email: str, password: str) -> None:
    """Make persisted credentials visible to clients created in this process."""
    os.environ["VITALS_GARMIN_EMAIL"] = email
    os.environ["VITALS_GARMIN_PASSWORD"] = password


def apply_schedule(app, settings: dict) -> None:
    """Re-register the jobs and push them onto the running scheduler.

    Best-effort on purpose: the settings *are* saved by the time this runs, so a
    scheduler that isn't up (tests, a worker that never started one) must not turn
    a successful save into a 500 — the new schedule is picked up at next boot
    either way.
    """
    from vitals.scheduler.jobs import register_all_jobs
    from vitals.scheduler.scheduler import apply_registry
    from web.deps import get_redis_client, get_session_factory

    scheduler = getattr(app.state, "scheduler", None)
    if scheduler is None:
        return
    try:
        register_all_jobs(settings)
        apply_registry(scheduler, get_session_factory(), get_redis_client())
    except Exception:
        logger.exception("could not apply the new schedule; it takes effect on restart")



@router.get("", response_model=SettingsView)
async def read_settings(
    request: Request,
    username: str = Depends(require_auth),
    db: AsyncSession = Depends(get_session),
    redis: Redis = Depends(get_redis),
) -> SettingsView:
    """Read the complete settings view model without leaking any secrets."""
    twofa = await twofa_service.get_state(db)
    proactive = await prefs.get_prefs(db)
    week_template = await day_plan.get_week_template(db)
    breaker = await login_breaker_state(redis)
    garmin_status = await garmin_weight_service.get_status(db)
    garmin_email, garmin_pwd = _garmin_credentials()

    enabled_modules = getattr(request.state, "enabled_modules", None)
    if not enabled_modules:
        enabled_modules = await modules_service.get_enabled_modules(db, redis)

    profile = ProfileSettings(**await profile_settings.read_profile(db))

    nutrition_goals = NutritionGoalsSettings(**await profile_settings.read_nutrition_goals(db))

    lang_code = getattr(request.state, "lang", None) or await language_service.get_language(db, redis)
    language = LanguageSettings(language=lang_code)

    modules = ModulesSettings(
        enabled_modules=enabled_modules,
        registry=[
            # Body composition is a tab of the weight section, so it is listed with Health.
            ModuleInfo(key=spec.key, rubric=spec.rubric or "health", core=spec.category == "core")
            for spec in modules_service.MODULE_REGISTRY.values()
        ],
    )

    ai = AiSettings(
        openrouter_api_key_set=bool(read_key("VITALS_OPENROUTER_API_KEY")),
        openrouter_base_url=read_key("VITALS_OPENROUTER_BASE_URL") or "https://openrouter.ai/api/v1",
        llm_model_digest=read_key("VITALS_LLM_MODEL_DIGEST") or "anthropic/claude-sonnet-4.6",
        llm_model_parser=read_key("VITALS_LLM_MODEL_PARSER") or "anthropic/claude-haiku-5.5",
        llm_model_brief=read_key("VITALS_LLM_MODEL_BRIEF") or "",
    )

    hevy = HevySettings(
        hevy_api_key_set=bool(read_key("VITALS_HEVY_API_KEY")),
    )

    garmin = GarminSettings(
        garmin_email=garmin_email,
        garmin_password_set=bool(garmin_pwd),
        garmin_credentials_configured=bool(garmin_email and garmin_pwd),
        garmin_weight_export_enabled=bool(garmin_status.get("enabled", False)),
        garmin_weight_status=garmin_status,
        breaker=breaker,
    )

    mcp = McpSettings(
        mcp_client_id=read_key("VITALS_MCP_CLIENT_ID") or "vitals-claude-connector",
        mcp_client_secret_set=bool(read_key("VITALS_MCP_CLIENT_SECRET")),
    )

    passkeys = await passkey_service.list_passkeys(db)
    passkey_handle = await passkey_service.peek_user_handle(db)
    rp = passkey_rp()
    security = SecuritySettings(
        twofa_enabled=twofa.enabled,
        twofa_pending=twofa.pending,
        passkeys_available=rp is not None,
        passkey_rp_id=rp.rp_id if rp is not None else None,
        passkey_user_id=(
            passkey_service.user_handle_text(passkey_handle) if passkey_handle else None
        ),
        passkeys=[
            PasskeyItem(
                id=p.id,
                name=p.name,
                credential_id=passkey_service.credential_id_text(p),
                backed_up=p.backed_up,
                created_at=p.created_at,
                last_used_at=p.last_used_at,
            )
            for p in passkeys
        ],
    )

    proactive_settings = ProactiveSettings(
        brief_time=proactive.get("brief_time", prefs.DEFAULTS["brief_time"]),
        evening_time=proactive.get("evening_time", prefs.DEFAULTS["evening_time"]),
        skincare_morning_time=proactive.get(
            "skincare_morning_time", prefs.DEFAULTS["skincare_morning_time"]
        ),
        skincare_evening_time=proactive.get(
            "skincare_evening_time", prefs.DEFAULTS["skincare_evening_time"]
        ),
        day_end=proactive.get("day_end", prefs.DEFAULTS["day_end"]),
        quiet_start=proactive.get("quiet_start", prefs.DEFAULTS["quiet_start"]),
        quiet_end=proactive.get("quiet_end", prefs.DEFAULTS["quiet_end"]),
        daily_budget=proactive.get("daily_budget", prefs.DEFAULTS["daily_budget"]),
        garmin_sync_hours=proactive.get("garmin_sync_hours", prefs.DEFAULTS["garmin_sync_hours"]),
        garmin_weight_export_minutes=proactive.get(
            "garmin_weight_export_minutes", prefs.DEFAULTS["garmin_weight_export_minutes"]
        ),
        garmin_weight_max_age_days=proactive.get(
            "garmin_weight_max_age_days", prefs.DEFAULTS["garmin_weight_max_age_days"]
        ),
        pulse_seconds=proactive.get("pulse_seconds", prefs.DEFAULTS["pulse_seconds"]),
        pulse_start_hour=proactive.get("pulse_start_hour", prefs.DEFAULTS["pulse_start_hour"]),
        pulse_end_hour=proactive.get("pulse_end_hour", prefs.DEFAULTS["pulse_end_hour"]),
        nudges=proactive.get("nudges", {}),
        week_template=week_template,
        weekly_digest_enabled=proactive.get(
            "weekly_digest_enabled", prefs.DEFAULTS["weekly_digest_enabled"]
        ),
        bot_enabled=proactive.get("bot_enabled", prefs.DEFAULTS["bot_enabled"]),
    )

    return SettingsView(
        username=username,
        profile=profile,
        nutrition_goals=nutrition_goals,
        language=language,
        modules=modules,
        ai=ai,
        hevy=hevy,
        garmin=garmin,
        mcp=mcp,
        security=security,
        proactive=proactive_settings,
    )


@router.post("/profile", response_model=SaveResponse)
async def update_profile(
    request: Request,
    body: ProfileUpdate,
    db: AsyncSession = Depends(get_session),
) -> SaveResponse:
    written = await profile_settings.apply_profile(
        db,
        height_cm=body.height_cm,
        sex=body.sex,
        user_age=body.user_age,
        timezone=body.timezone,
        user_program=body.user_program,
        user_goals=body.user_goals,
    )
    await db.commit()
    if "VITALS_TIMEZONE" in written:
        profile_settings.apply_timezone_to_scheduler(request.app, written["VITALS_TIMEZONE"])
    return SaveResponse(saved=True)


@router.post("/nutrition", response_model=SaveResponse)
async def update_nutrition_goals(
    body: NutritionGoalsUpdate,
    db: AsyncSession = Depends(get_session),
) -> SaveResponse:
    await profile_settings.apply_nutrition_goals(
        db,
        protein_target_g=body.nutrition_protein_target_g,
        calories_min=body.nutrition_calories_min,
        calories_max=body.nutrition_calories_max,
    )
    await db.commit()
    return SaveResponse(saved=True)


@router.post("/language", response_model=SaveResponse)
async def update_language(
    body: LanguageUpdate,
    db: AsyncSession = Depends(get_session),
    redis: Redis = Depends(get_redis),
) -> SaveResponse:
    await language_service.set_language(db, body.language, redis)
    await db.commit()
    return SaveResponse(saved=True)


@router.post("/modules", response_model=SaveResponse)
async def toggle_module(
    body: ModuleToggleUpdate,
    db: AsyncSession = Depends(get_session),
    redis: Redis = Depends(get_redis),
    _rl: None = Depends(rate_limit("settings_modules", limit=30, window=60)),
) -> SaveResponse:
    try:
        state = await modules_service.set_module_enabled(db, key=body.module, enabled=body.enabled)
    except ModuleToggleError as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc))

    await db.commit()
    await modules_service.prime_cache(redis, state)
    return SaveResponse(saved=True)


@router.post("/ai", response_model=SaveResponse)
async def update_ai(body: AiUpdate) -> SaveResponse:
    updates: dict[str, str] = {}
    if body.openrouter_api_key is not None:
        key = body.openrouter_api_key.strip()
        if key and not _is_sentinel(key):
            updates["VITALS_OPENROUTER_API_KEY"] = key
    if body.openrouter_base_url is not None:
        updates["VITALS_OPENROUTER_BASE_URL"] = body.openrouter_base_url.strip()
    if body.llm_model_digest is not None:
        updates["VITALS_LLM_MODEL_DIGEST"] = body.llm_model_digest.strip()
    if body.llm_model_parser is not None:
        updates["VITALS_LLM_MODEL_PARSER"] = body.llm_model_parser.strip()
    if body.llm_model_brief is not None:
        updates["VITALS_LLM_MODEL_BRIEF"] = body.llm_model_brief.strip()

    if updates:
        write_keys(updates)
        for k, v in updates.items():
            if v:
                os.environ[k] = v
            else:
                os.environ.pop(k, None)
    return SaveResponse(saved=True)


@router.post("/hevy", response_model=SaveResponse)
async def update_hevy(body: HevyUpdate) -> SaveResponse:
    updates: dict[str, str] = {}
    if body.hevy_api_key is not None:
        key = body.hevy_api_key.strip()
        if key and not _is_sentinel(key):
            updates["VITALS_HEVY_API_KEY"] = key

    if updates:
        write_keys(updates)
    return SaveResponse(saved=True)


@router.post("/garmin", response_model=SaveResponse)
async def update_garmin(body: GarminUpdate) -> SaveResponse:
    stored_email, stored_password = _garmin_credentials()
    submitted_email = (body.garmin_email or "").strip()
    submitted_password = (body.garmin_password or "").strip()
    effective_email = submitted_email or stored_email
    effective_password = (
        submitted_password
        if submitted_password and not _is_sentinel(submitted_password)
        else stored_password
    )

    updates: dict[str, str] = {}
    if submitted_email:
        updates["VITALS_GARMIN_EMAIL"] = submitted_email
    if submitted_password and not _is_sentinel(submitted_password):
        updates["VITALS_GARMIN_PASSWORD"] = submitted_password

    if updates:
        write_keys(updates)
    _activate_garmin_credentials(effective_email, effective_password)
    return SaveResponse(saved=True)


@router.post("/garmin/weight-toggle", response_model=SaveResponse)
async def toggle_garmin_weight(
    body: GarminWeightToggleUpdate,
    db: AsyncSession = Depends(get_session),
    _rl: None = Depends(rate_limit("garmin_weight_toggle", limit=20, window=60)),
) -> SaveResponse:
    email, password = _garmin_credentials()
    if body.enabled and not (email and password):
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="credentials_required",
        )

    if body.enabled:
        _activate_garmin_credentials(email, password)
    await garmin_weight_service.set_enabled(db, body.enabled)
    await db.commit()
    return SaveResponse(saved=True)


@router.post("/garmin/weight/send-now", response_model=StatusResponse)
async def send_garmin_weight(
    db: AsyncSession = Depends(get_session),
    redis: Redis = Depends(get_redis),
    _rl: None = Depends(rate_limit("garmin_weight_send_now", limit=6, window=3600)),
) -> StatusResponse:
    try:
        result = await garmin_weight_service.send_now(db, redis=redis)
        await db.commit()
        action = str(result.get("status") or "done")
    except Exception:
        await db.rollback()
        logger.exception("Could not run Garmin weight reconciliation")
        action = "error"
    return StatusResponse(status=action)


@router.post("/mcp", response_model=SaveResponse)
async def update_mcp(body: McpUpdate) -> SaveResponse:
    updates: dict[str, str] = {}
    if body.mcp_client_id is not None and body.mcp_client_id.strip():
        updates["VITALS_MCP_CLIENT_ID"] = body.mcp_client_id.strip()
    if body.mcp_client_secret is not None:
        sec = body.mcp_client_secret.strip()
        if sec and not _is_sentinel(sec):
            updates["VITALS_MCP_CLIENT_SECRET"] = sec

    if updates:
        write_keys(updates)
        for k, v in updates.items():
            os.environ[k] = v
    return SaveResponse(saved=True)


@router.post("/password", response_model=SaveResponse)
async def update_password(
    body: PasswordChangeUpdate,
    response: Response,
) -> SaveResponse:
    cfg = get_web_config()
    if not authenticate(cfg.auth_username, body.old_password):
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="wrong_password",
        )
    if not body.new_password or len(body.new_password) < 8:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="password_too_short",
        )
    if body.new_password != body.new_password_confirm:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="password_mismatch",
        )

    hashed = hash_password(body.new_password)
    write_keys({"VITALS_AUTH_PASSWORD_HASH": hashed})
    os.environ["VITALS_AUTH_PASSWORD_HASH"] = hashed

    # Re-issue cookie so session stays active
    token = create_session(cfg.auth_username)
    set_session_cookie(response, token)
    return SaveResponse(saved=True)


@router.post("/2fa/start", response_model=TwoFaStartResponse)
async def start_twofa(
    username: str = Depends(require_auth),
    db: AsyncSession = Depends(get_session),
) -> TwoFaStartResponse:
    """Start 2FA enrolment: mints an unconfirmed secret and returns the setup payload."""
    state = await twofa_service.get_state(db)
    if state.enabled:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="twofa_already_enabled",
        )
    secret = await twofa_service.start_enrolment(db)
    await db.commit()

    uri = twofa_service.provisioning_uri(secret, account=username)
    try:
        qr = twofa_service.qr_svg(uri)
    except Exception:
        qr = ""
    return TwoFaStartResponse(
        secret=twofa_service.format_secret(secret),
        otpauth_uri=uri,
        qr_svg=qr,
    )


@router.post("/2fa/enable", response_model=SaveResponse)
async def enable_twofa(
    body: TwoFaCodeUpdate,
    db: AsyncSession = Depends(get_session),
    _rl: None = Depends(rate_limit("twofa_setup", limit=10, window=300)),
) -> SaveResponse:
    success = await twofa_service.confirm_enrolment(db, body.code)
    if not success:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="twofa_bad_code",
        )
    await db.commit()
    return SaveResponse(saved=True)


@router.post("/2fa/disable", response_model=SaveResponse)
async def disable_twofa(
    body: TwoFaCodeUpdate,
    db: AsyncSession = Depends(get_session),
    _rl: None = Depends(rate_limit("twofa_setup", limit=10, window=300)),
) -> SaveResponse:
    success = await twofa_service.disable(db, body.code)
    if not success:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="twofa_bad_code",
        )
    await db.commit()
    return SaveResponse(saved=True)


# ── Passkeys ──────────────────────────────────────────────────────────────────
# Adding one needs only the session: the owner chose that over asking for the
# password again. Removing one takes access away rather than granting it.


def _passkey_rp_or_refuse() -> passkey_service.RelyingParty:
    rp = passkey_rp()
    if rp is None:
        raise ValueError(t("settings.passkeys_unavailable"))
    return rp


@router.post("/passkeys/register/options", response_model=dict[str, Any])
async def start_passkey_registration(
    response: Response,
    username: str = Depends(require_auth),
    db: AsyncSession = Depends(get_session),
    redis: Redis = Depends(get_redis),
    _rl: None = Depends(rate_limit("passkey_setup", limit=20, window=300)),
) -> dict[str, Any]:
    """Options for ``navigator.credentials.create()``; the challenge waits in Redis."""
    rp = _passkey_rp_or_refuse()
    options, challenge = await passkey_service.registration_options(db, rp, username=username)
    # The user handle is minted on the first registration and must outlive it.
    await db.commit()
    try:
        ceremony_id = await passkey_service.start_ceremony(
            redis, passkey_service.REGISTER, challenge
        )
    except Exception:
        logger.warning("passkey ceremony store unavailable", exc_info=True)
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE)
    set_passkey_ceremony_cookie(response, ceremony_id)
    return json.loads(options)


@router.post("/passkeys/register/verify", response_model=SaveResponse)
async def finish_passkey_registration(
    body: PasskeyRegistrationUpdate,
    request: Request,
    response: Response,
    db: AsyncSession = Depends(get_session),
    redis: Redis = Depends(get_redis),
    _rl: None = Depends(rate_limit("passkey_setup", limit=20, window=300)),
) -> SaveResponse:
    rp = _passkey_rp_or_refuse()
    challenge = await passkey_service.take_ceremony(
        redis, request.cookies.get(PASSKEY_CEREMONY_COOKIE), passkey_service.REGISTER
    )
    clear_passkey_ceremony_cookie(response)
    if challenge is None:
        raise ValueError(t("settings.error.passkey_expired"))
    try:
        await passkey_service.finish_registration(
            db,
            rp,
            credential=body.credential,
            challenge=challenge,
            name=body.name.strip() or t("settings.passkey_default_name"),
        )
    except passkey_service.PasskeyError as exc:
        if exc.code == "already_registered":
            raise ValueError(t("settings.error.passkey_already_registered"))
        raise ValueError(t("settings.error.passkey_failed"))
    await db.commit()
    return SaveResponse(saved=True)


@router.delete("/passkeys/{passkey_id}", response_model=SaveResponse)
async def delete_passkey(
    passkey_id: int,
    db: AsyncSession = Depends(get_session),
) -> SaveResponse:
    if not await passkey_service.delete_passkey(db, passkey_id):
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND)
    await db.commit()
    return SaveResponse(saved=True)


@router.post("/proactive", response_model=SaveResponse)
async def update_proactive(
    request: Request,
    body: ProactiveUpdate,
    db: AsyncSession = Depends(get_session),
) -> SaveResponse:
    current = await prefs.get_prefs(db)
    raw_prefs = dict(current)

    if body.brief_time is not None:
        raw_prefs["brief_time"] = body.brief_time
    if body.evening_time is not None:
        raw_prefs["evening_time"] = body.evening_time
    if body.skincare_morning_time is not None:
        raw_prefs["skincare_morning_time"] = body.skincare_morning_time
    if body.skincare_evening_time is not None:
        raw_prefs["skincare_evening_time"] = body.skincare_evening_time
    if body.day_end is not None:
        raw_prefs["day_end"] = body.day_end
    if body.quiet_start is not None:
        raw_prefs["quiet_start"] = body.quiet_start
    if body.quiet_end is not None:
        raw_prefs["quiet_end"] = body.quiet_end
    if body.daily_budget is not None:
        raw_prefs["daily_budget"] = body.daily_budget
    if body.garmin_sync_hours is not None:
        raw_prefs["garmin_sync_hours"] = body.garmin_sync_hours
    if body.garmin_weight_export_minutes is not None:
        raw_prefs["garmin_weight_export_minutes"] = body.garmin_weight_export_minutes
    if body.garmin_weight_max_age_days is not None:
        raw_prefs["garmin_weight_max_age_days"] = body.garmin_weight_max_age_days
    if body.pulse_seconds is not None:
        raw_prefs["pulse_seconds"] = body.pulse_seconds
    if body.pulse_start_hour is not None:
        raw_prefs["pulse_start_hour"] = body.pulse_start_hour
    if body.pulse_end_hour is not None:
        raw_prefs["pulse_end_hour"] = body.pulse_end_hour
    if body.nudges is not None:
        raw_prefs["nudges"] = {c: c in body.nudges for c in prefs.NUDGE_CATEGORIES}
    if body.weekly_digest_enabled is not None:
        raw_prefs["weekly_digest_enabled"] = body.weekly_digest_enabled
    if body.bot_enabled is not None:
        raw_prefs["bot_enabled"] = body.bot_enabled

    settings = await prefs.set_prefs(db, raw_prefs)

    if body.week_template is not None:
        await day_plan.set_week_template(db, body.week_template)

    await db.commit()
    apply_schedule(request.app, settings)

    adjusted = raw_prefs != settings
    return SaveResponse(saved=True, adjusted=adjusted)


@router.get("/export")
async def export_backup(
    db: AsyncSession = Depends(get_session),
    _rl: None = Depends(rate_limit("data_export", limit=2, window=60)),
) -> Response:
    snapshot = await data_portability_service.export_full(db)
    body = json.dumps(snapshot, ensure_ascii=False, indent=2, default=str)
    filename = f"vitals_backup_{today_local().strftime('%Y%m%d')}.json"
    return Response(
        content=body,
        media_type="application/json",
        headers={"Content-Disposition": f'attachment; filename="{filename}"'},
    )


def _llm_export_filename(since: Optional[date], until: Optional[date]) -> str:
    if since is not None and until is not None:
        return f"vitals_llm_{since.isoformat()}_{until.isoformat()}.json"
    if since is not None:
        return f"vitals_llm_from_{since.isoformat()}.json"
    if until is not None:
        return f"vitals_llm_until_{until.isoformat()}.json"
    return f"vitals_llm_{today_local().strftime('%Y%m%d')}.json"


@router.get(
    "/export-llm",
    responses={status.HTTP_400_BAD_REQUEST: {"model": InvalidBody}},
)
async def export_llm(
    since: Optional[date] = Query(default=None),
    until: Optional[date] = Query(default=None),
    db: AsyncSession = Depends(get_session),
    _rl: None = Depends(rate_limit("data_export", limit=2, window=60)),
) -> Response:
    if since is not None and until is not None and until < since:
        raise ValueError(t("settings.export_llm_bad_period"))
    snapshot = await data_portability_service.export_llm(db, since=since, until=until)
    body = json.dumps(snapshot, ensure_ascii=False, indent=2, default=str)
    filename = _llm_export_filename(since, until)
    return Response(
        content=body,
        media_type="application/json",
        headers={"Content-Disposition": f'attachment; filename="{filename}"'},
    )


@router.post("/import", response_model=ImportResult)
async def import_backup(
    request: Request,
    db: AsyncSession = Depends(get_session),
    backup_file: UploadFile = File(...),
    _rl: None = Depends(rate_limit("data_import", limit=2, window=60)),
) -> ImportResult:
    validate_extension(backup_file.filename, JSON_EXTS)
    raw = await read_capped(backup_file, max_bytes=VCF_MAX_BYTES)
    try:
        payload = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=t("import.error.bad_json", msg=exc.msg, line=exc.lineno),
        )

    try:
        stats = await data_portability_service.import_full(db, payload)
    except data_portability_service.PortabilityError as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc))

    await db.commit()
    # The restore rewrote ``app_settings``, saved profile included: resync the
    # live overlay so the restored values apply now, not after a restart.
    await profile_store.load(db)
    profile_settings.apply_timezone_to_scheduler(request.app, load_config().timezone)
    return ImportResult(summary=stats.summary(), restored=True)


@router.post("/restart", response_model=StatusResponse)
async def restart_container(username: str = Depends(require_auth)) -> StatusResponse:
    logger.info("User %s requested container restart via API. Terminating in 500ms...", username)

    async def shutdown():
        await asyncio.sleep(0.5)
        os.kill(os.getpid(), signal.SIGTERM)

    asyncio.create_task(shutdown())
    return StatusResponse(status="restarting")
