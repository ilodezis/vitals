"""Broadcasting climate metrics to a GeekMagic HelloCubic-Lite display on the LAN.

Pillow renders a 240x240 baseline JPEG at 2x supersampling (pure black background
= 100% transparent glass in the holographic prism). Designed for 2-3 m legibility
on a 1.3-inch semi-transparent prism: a 16-block radial LED arc around a giant
CO2 figure, a bold 22 px trend/ETA or window action inside the arc mouth, and
large 32 px temperature and humidity readouts colored by comfort thresholds.

Two buffers (``vitals-air-a.jpg`` / ``vitals-air-b.jpg``) alternate so updates
never flicker. Rounded state signatures deduplicate uploads to protect flash
memory.

Non-blocking: runs in APScheduler, skips on timeouts/disconnects without delaying
the main SCD41 sensor poller. A station that stopped reporting gets an OFFLINE
frame instead of its last reading, and a reading with gaps (the sensor warming up)
renders dashes rather than failing the job.
"""
from __future__ import annotations

import asyncio
import functools
import io
import logging
import math
import urllib.request
import uuid
from pathlib import Path
from typing import Callable, Optional, Sequence

from redis.asyncio import Redis
from sqlalchemy.ext.asyncio import AsyncSession, async_sessionmaker

from vitals.config import load_config
from vitals.services import modules_service
from vitals.services.environment import live as live_mod
from vitals.services.environment import settings as env_settings
from vitals.services.environment.types import (
    STATUS_NEVER,
    STATUS_ONLINE,
    STATUS_STALE,
    ZONE_BAD,
    ZONE_GOOD,
    ZONE_OK,
    ZONE_WARN,
)
from vitals.services.language_service import get_language
from vitals.utils.timeutils import to_local_naive

logger = logging.getLogger(__name__)

CUBIC_BUFFER_KEY = "environment:cubic:buffer"       # "a" or "b"
CUBIC_LAST_STATE_KEY = "environment:cubic:state"     # state signature
CUBIC_STATE_TTL = 3600                               # seconds

# Canvas geometry: render at 2x (480x480) and Lanczos-downscale to 240x240 so
# radial LED blocks, arrows and glyphs stay crisp on the prism.
_W = 240
_H = 240
_SCALE = 2
_LAYOUT_VERSION = "v=3"

# Radial LED arc geometry (240° sweep around the hero CO2 figure)
_ARC_CX = 120.0
_ARC_CY = 106.0
_ARC_R_IN = 84.0
_ARC_R_OUT = 98.0
_ARC_START_DEG = 150.0
_ARC_END_DEG = 390.0
_ARC_BLOCKS = 16
_ARC_GAP_DEG = 4.0

_FONT_PATH = Path(__file__).resolve().parents[2] / "assets" / "fonts" / "Geologica.ttf"

# High-contrast palette calibrated for a holographic prism (#000000 = clear glass).
_BG = (0, 0, 0)
_C_GOOD = (46, 232, 138)
_C_OK = (212, 228, 76)
_C_WARN = (255, 172, 46)
_C_BAD = (255, 76, 98)
_C_COOL = (86, 204, 242)
_C_HOT = (255, 118, 84)
_C_DRY = (255, 152, 56)
_C_HI = (246, 248, 252)
_C_MID = (168, 180, 196)
_C_DIM = (96, 108, 124)
_C_OFF = (34, 38, 46)

_ZONE_COLOR = {
    ZONE_GOOD: _C_GOOD,
    ZONE_OK: _C_OK,
    ZONE_WARN: _C_WARN,
    ZONE_BAD: _C_BAD,
}

_COPY: dict[str, dict[str, str]] = {
    "en": {
        "window": "OPEN",
        "min_unit": "m",
        "stale": "STALE",
        "offline": "OFFLINE",
        "no_data": "NO DATA",
    },
    "ru": {
        "window": "ОКНО",
        "min_unit": "м",
        "stale": "СТАРО",
        "offline": "НЕТ СВЯЗИ",
        "no_data": "НЕТ ДАННЫХ",
    },
}


class _ChangeLog:
    """Logs a channel's outcome only when it changes. The job ticks every 30 s: a
    display that stays unreachable must not repeat the same warning all night, and
    a failure must not hide at debug level either."""

    def __init__(self) -> None:
        self._last: dict[str, str] = {}

    def note(self, channel: str, outcome: str, detail: str = "") -> None:
        previous = self._last.get(channel)
        self._last[channel] = outcome
        if outcome == previous:
            return
        if outcome == "ok":
            if previous is not None:
                logger.info("HelloCubic %s recovered", channel)
            return
        logger.warning("HelloCubic %s: %s%s", channel, outcome, f" ({detail})" if detail else "")

    def reset(self) -> None:
        self._last.clear()


_change_log = _ChangeLog()


def _zone_for(co2: float, cfg: env_settings.EnvSettings) -> str:
    if co2 < cfg.co2_ok_max:
        return ZONE_GOOD
    if co2 < cfg.co2_warn:
        return ZONE_OK
    if co2 < cfg.co2_bad:
        return ZONE_WARN
    return ZONE_BAD


@functools.lru_cache(maxsize=32)
def _load_font(size: int, weight: str = "Bold"):
    from PIL import ImageFont

    px = size * _SCALE
    if _FONT_PATH.is_file():
        try:
            font = ImageFont.truetype(str(_FONT_PATH), px)
            try:
                font.set_variation_by_name(weight)
            except Exception:
                pass
            return font
        except Exception:
            logger.debug("HelloCubic: failed to load %s, falling back to default font", _FONT_PATH)
    return ImageFont.load_default(size=px)


def _encode(img) -> bytes:
    from PIL import Image

    if img.size != (_W, _H):
        img = img.resize((_W, _H), Image.Resampling.LANCZOS)
    buf = io.BytesIO()
    # Baseline JPEG, quality 85, no progressive (ESP hardware decoder requirement)
    img.save(buf, format="JPEG", quality=85, progressive=False)
    return buf.getvalue()


def _round_eta(mins: float) -> Optional[int]:
    """Human-friendly ETA in minutes (1..60), bucketed by 5 min above 15 min so
    flash writes are not triggered every minute."""
    m = int(round(mins))
    if m < 1 or m > 60:
        return None
    if m > 15:
        m = int(round(m / 5.0) * 5)
    return m


# ── Vector primitives (drawn at 2x supersampling) ─────────────────────────────
def _draw_wedge_block(
    draw,
    cx: float,
    cy: float,
    r_in: float,
    r_out: float,
    deg0: float,
    deg1: float,
    color: tuple[int, int, int],
) -> None:
    """Smoothly sampled trapezoidal LED block on a circular arc."""
    s = _SCALE
    steps = 8
    outer = []
    inner = []
    for k in range(steps + 1):
        d = deg0 + (deg1 - deg0) * (k / steps)
        rad = math.radians(d)
        cos_a, sin_a = math.cos(rad), math.sin(rad)
        outer.append(((cx + r_out * cos_a) * s, (cy + r_out * sin_a) * s))
        inner.append(((cx + r_in * cos_a) * s, (cy + r_in * sin_a) * s))
    draw.polygon(outer + list(reversed(inner)), fill=color)


def _draw_led_arc(
    draw,
    co2: Optional[float],
    cfg: env_settings.EnvSettings,
    *,
    is_bad: bool = False,
    muted: bool = False,
) -> None:
    """16 radial LED equalizer blocks spanning 240° around the hero CO2 figure."""
    s = _SCALE
    lo = 400.0
    hi = max(float(cfg.co2_bad) + 320.0, 1720.0)
    span = hi - lo
    step_deg = (_ARC_END_DEG - _ARC_START_DEG) / _ARC_BLOCKS

    if co2 is None:
        lit = 0
    else:
        frac = max(0.0, min(1.0, (float(co2) - lo) / span))
        lit = max(1, min(_ARC_BLOCKS, int(math.ceil(frac * _ARC_BLOCKS))))

    for i in range(_ARC_BLOCKS):
        d0 = _ARC_START_DEG + i * step_deg + _ARC_GAP_DEG * 0.5
        d1 = _ARC_START_DEG + (i + 1) * step_deg - _ARC_GAP_DEG * 0.5
        v_rep = lo + (i + 0.5) / _ARC_BLOCKS * span
        bcol = _ZONE_COLOR[_zone_for(v_rep, cfg)]
        if i < lit:
            if muted:
                col = _C_DIM
            elif is_bad:
                col = _C_BAD
            else:
                col = bcol
        else:
            col = _C_OFF if muted else (bcol[0] // 6, bcol[1] // 6, bcol[2] // 6)
        _draw_wedge_block(draw, _ARC_CX, _ARC_CY, _ARC_R_IN, _ARC_R_OUT, d0, d1, col)

    # Crisp white indicator dot on the leading lit LED block
    if lit > 0 and not muted:
        dm = _ARC_START_DEG + (lit - 0.5) * step_deg
        rad = math.radians(dm)
        rm = (_ARC_R_IN + _ARC_R_OUT) * 0.5
        lx = (_ARC_CX + rm * math.cos(rad)) * s
        ly = (_ARC_CY + rm * math.sin(rad)) * s
        draw.ellipse([lx - 2.6 * s, ly - 2.6 * s, lx + 2.6 * s, ly + 2.6 * s], fill=_C_HI)


def _draw_big_arrow(
    draw, cx: float, cy: float, direction: str, color: tuple[int, int, int], size: float = 7.5
) -> None:
    s = _SCALE
    sz = size * s
    x, y = cx * s, cy * s
    if direction == "up":
        pts = [(x, y - sz * 0.72), (x + sz * 0.88, y + sz * 0.62), (x - sz * 0.88, y + sz * 0.62)]
    else:
        pts = [(x, y + sz * 0.72), (x + sz * 0.88, y - sz * 0.62), (x - sz * 0.88, y - sz * 0.62)]
    draw.polygon(pts, fill=color)


def _draw_dotted_divider(draw, y: float = 178.0) -> None:
    s = _SCALE
    for dx in range(18, _W - 16, 12):
        draw.ellipse([(dx - 1.5) * s, y * s, (dx + 1.5) * s, (y + 3.0) * s], fill=_C_OFF)


def render_air_frame(
    co2: Optional[float],
    temp: Optional[float],
    rh: Optional[float],
    trend: str = "flat",
    co2_zone: str = "good",
    stale: bool = False,
    *,
    slope_ppm_per_h: Optional[float] = None,
    history: Optional[Sequence[float]] = None,  # kept for backwards compatibility
    lang: str = "en",
    settings: Optional[env_settings.EnvSettings] = None,
) -> bytes:
    """Render a 240x240 baseline JPEG for the HelloCubic prism (1+3A Reactor HUD).

    Zero small text: every element is sized to read cleanly across a room through
    a 1.3-inch holographic prism. ``stale`` mutes the arc and digits so an old
    reading never passes for live room air.
    """
    from PIL import Image, ImageDraw

    del history  # intentionally unused in the large-scale prism layout
    s = _SCALE
    cfg = settings or env_settings.DEFAULTS
    copy = _COPY.get(lang, _COPY["en"])

    img = Image.new("RGB", (_W * s, _H * s), color=_BG)
    draw = ImageDraw.Draw(img)

    if co2 is None:
        zone = "none"
        z_color = _C_MID
    else:
        zone = co2_zone if co2_zone in _ZONE_COLOR else _zone_for(co2, cfg)
        z_color = _ZONE_COLOR[zone]
    if stale:
        z_color = _C_MID

    is_bad = (zone == ZONE_BAD) and not stale
    moving_slope = (
        not stale and slope_ppm_per_h is not None and abs(slope_ppm_per_h) >= 40
    )
    legacy_trend = (
        not stale and slope_ppm_per_h is None and trend in ("up", "down")
    )
    has_sub_cue = is_bad or stale or moving_slope or legacy_trend

    # 1. Radial 16-block LED arc
    _draw_led_arc(draw, co2, cfg, is_bad=is_bad, muted=stale or co2 is None)

    # 2. Giant CO2 figure centered inside the arc
    co2_str = "---" if co2 is None else str(max(0, int(round(co2))))
    hero_size = 62 if len(co2_str) >= 4 else 74
    f_hero = _load_font(hero_size, "Bold")
    hb = draw.textbbox((0, 0), co2_str, font=f_hero)
    hx = _ARC_CX * s - (hb[2] - hb[0]) * 0.5 - hb[0]
    y_center = (_ARC_CY - 6.0) if has_sub_cue else (_ARC_CY + 3.0)
    hy = y_center * s - (hb[1] + hb[3]) * 0.5
    draw.text((hx, hy), co2_str, fill=z_color, font=f_hero)

    # 3. Bold 20-22 px cue inside the lower arc mouth (only when actionable/moving)
    mid_y = _ARC_CY + 40.0
    if stale:
        f_st = _load_font(18, "Bold")
        sb = draw.textbbox((0, 0), copy["stale"], font=f_st)
        draw.text(
            (_ARC_CX * s - (sb[2] - sb[0]) * 0.5 - sb[0], mid_y * s - (sb[1] + sb[3]) * 0.5),
            copy["stale"],
            fill=_C_WARN,
            font=f_st,
        )
    elif is_bad and (slope_ppm_per_h is None or slope_ppm_per_h > -80):
        draw.rounded_rectangle(
            [62 * s, (mid_y - 16) * s, 178 * s, (mid_y + 16) * s],
            radius=10 * s,
            fill=_C_BAD,
        )
        f_act = _load_font(21, "Bold")
        ab = draw.textbbox((0, 0), copy["window"], font=f_act)
        draw.text(
            (_ARC_CX * s - (ab[2] - ab[0]) * 0.5 - ab[0], mid_y * s - (ab[1] + ab[3]) * 0.5),
            copy["window"],
            fill=_BG,
            font=f_act,
        )
    elif moving_slope and slope_ppm_per_h is not None:
        up = slope_ppm_per_h > 0
        val = int(round(abs(slope_ppm_per_h) / 10.0) * 10)
        col = (_C_BAD if slope_ppm_per_h >= 200 else _C_WARN) if up else _C_GOOD

        txt = f"{'+' if up else '−'}{val}"
        if not up and co2 is not None and co2 >= cfg.co2_ok_max:
            target = cfg.co2_bad if is_bad else cfg.co2_ok_max
            mins = _round_eta((co2 - target) / (-slope_ppm_per_h) * 60.0)
            if mins is not None:
                txt = f"~{mins}{copy['min_unit']}"

        f_tr = _load_font(22, "Bold")
        tb = draw.textbbox((0, 0), txt, font=f_tr)
        tw = (tb[2] - tb[0]) / s
        gap = 20.0
        ax = (_W - (tw + gap)) * 0.5
        if is_bad:
            # Green outlined pill when actively ventilating out of BAD
            px0 = max(46.0, ax - 14.0)
            px1 = min(_W - 46.0, _W - px0)
            draw.rounded_rectangle(
                [px0 * s, (mid_y - 16) * s, px1 * s, (mid_y + 16) * s],
                radius=10 * s,
                outline=_C_GOOD,
                width=int(2.4 * s),
            )
        _draw_big_arrow(draw, ax + 6.5, mid_y, "up" if up else "down", col, size=7.5)
        draw.text(
            ((ax + gap) * s - tb[0], mid_y * s - (tb[1] + tb[3]) * 0.5),
            txt,
            fill=col,
            font=f_tr,
        )
    elif legacy_trend:
        t_col = _C_WARN if trend == "up" else _C_GOOD
        _draw_big_arrow(draw, _ARC_CX, mid_y, trend, t_col, size=8.5)

    # 4. Dotted cyber divider
    _draw_dotted_divider(draw, y=178.0)

    # 5. Huge bottom temperature & humidity (32 px Bold) colored by comfort thresholds
    temp_col = _C_HI
    if temp is None:
        t_str, temp_col = "--.-°", _C_DIM
    else:
        if temp > cfg.temp_day_max:
            temp_col = _C_HOT
        elif temp < cfg.temp_day_min:
            temp_col = _C_COOL
        t_str = f"{temp:.1f}°"

    rh_col = _C_HI
    if rh is None:
        h_str, rh_col = "--%", _C_DIM
    else:
        if rh < cfg.rh_alert_low:
            rh_col = _C_DRY
        elif rh < cfg.rh_min:
            rh_col = _C_WARN
        elif rh > cfg.rh_max:
            rh_col = _C_COOL
        h_str = f"{rh:.0f}%"

    f_bot = _load_font(32, "Bold")
    tb = draw.textbbox((0, 0), t_str, font=f_bot)
    draw.text((16 * s - tb[0], 190 * s), t_str, fill=temp_col, font=f_bot)
    rhb = draw.textbbox((0, 0), h_str, font=f_bot)
    draw.text(((_W - 16) * s - (rhb[2] - rhb[0]) - rhb[0], 190 * s), h_str, fill=rh_col, font=f_bot)

    return _encode(img)


def render_status_frame(
    label: str, since: Optional[str] = None, *, lang: str = "en"
) -> bytes:
    """A frame saying there is no current reading — matching the Reactor LED arc."""
    from PIL import Image, ImageDraw

    s = _SCALE
    copy = _COPY.get(lang, _COPY["en"])
    img = Image.new("RGB", (_W * s, _H * s), color=_BG)
    draw = ImageDraw.Draw(img)

    _draw_led_arc(draw, None, env_settings.DEFAULTS, muted=True)

    localized = {
        "OFFLINE": copy["offline"],
        "NO DATA": copy["no_data"],
    }.get(label, label)

    f_big = _load_font(22, "Bold")
    tb = draw.textbbox((0, 0), localized, font=f_big)
    draw.text(
        (_ARC_CX * s - (tb[2] - tb[0]) * 0.5 - tb[0], (_ARC_CY + 4.0) * s - (tb[1] + tb[3]) * 0.5),
        localized,
        fill=_C_WARN,
        font=f_big,
    )

    _draw_dotted_divider(draw, y=178.0)

    if since:
        f_sub = _load_font(22, "Bold")
        sb = draw.textbbox((0, 0), since, font=f_sub)
        draw.text(
            (_ARC_CX * s - (sb[2] - sb[0]) * 0.5 - sb[0], 194 * s),
            since,
            fill=_C_MID,
            font=f_sub,
        )

    return _encode(img)


def _http_upload_and_set(base_url: str, filename: str, jpeg_bytes: bytes, timeout: float = 4.0) -> bool:
    """Synchronous upload & display switch via urllib.request (handles duplicate Content-Length headers)."""
    base = base_url.rstrip("/")
    boundary = uuid.uuid4().hex
    body = (
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="update"; filename="{filename}"\r\n'
        f"Content-Type: image/jpeg\r\n\r\n"
    ).encode("utf-8") + jpeg_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")

    # 1. Upload file
    upload_url = f"{base}/doUpload?dir=/image/"
    req = urllib.request.Request(
        upload_url,
        data=body,
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        if resp.status != 200:
            return False

    # 2. Switch image
    set_url = f"{base}/set?img=/image/{filename}"
    req_show = urllib.request.Request(set_url)
    with urllib.request.urlopen(req_show, timeout=timeout) as resp:
        if resp.status != 200:
            return False

    # 3. Ensure Theme = 2 (Photo Album)
    theme_url = f"{base}/set?theme=2"
    req_theme = urllib.request.Request(theme_url)
    with urllib.request.urlopen(req_theme, timeout=timeout) as resp:
        pass

    return True


async def _push_frame(
    cubic_url: str,
    state_sig: str,
    render: Callable[[], bytes],
    redis: Optional[Redis],
) -> bool:
    """Upload a frame unless the display already shows this state, alternating the
    two buffers so the switch never flickers."""
    current_buffer = "a"
    if redis is not None:
        try:
            cached_sig = await redis.get(CUBIC_LAST_STATE_KEY)
            cached_str = cached_sig.decode("utf-8") if isinstance(cached_sig, bytes) else str(cached_sig or "")
            if cached_str == state_sig:
                # Value unchanged, skip flash write!
                return True
            prev_buf = await redis.get(CUBIC_BUFFER_KEY)
            if prev_buf:
                buf_str = prev_buf.decode("utf-8") if isinstance(prev_buf, bytes) else str(prev_buf)
                current_buffer = "b" if buf_str == "a" else "a"
            _change_log.note("state cache", "ok")
        except Exception as exc:
            # Without the cache every tick rewrites the display's flash.
            _change_log.note("state cache", "unavailable", str(exc))

    next_filename = f"vitals-air-{current_buffer}.jpg"
    jpeg_bytes = render()

    try:
        ok = await asyncio.to_thread(_http_upload_and_set, cubic_url, next_filename, jpeg_bytes)
    except Exception as exc:
        _change_log.note("display", "update failed", f"{type(exc).__name__}: {exc}")
        return False
    if not ok:
        _change_log.note("display", "update rejected", "non-200 answer")
        return False
    _change_log.note("display", "ok")

    if redis is not None:
        try:
            await redis.set(CUBIC_LAST_STATE_KEY, state_sig, ex=CUBIC_STATE_TTL)
            await redis.set(CUBIC_BUFFER_KEY, current_buffer, ex=CUBIC_STATE_TTL)
        except Exception as exc:
            _change_log.note("state cache", "unavailable", str(exc))
    return True


def _sig_part(value: Optional[float], fmt: Callable[[float], str]) -> str:
    return "-" if value is None else fmt(value)


def _build_state_sig(
    co2: Optional[float],
    temp: Optional[float],
    rh: Optional[float],
    trend: str,
    co2_zone: str,
    stale: bool,
    slope_ppm_per_h: Optional[float],
    lang: str,
    settings: Optional[env_settings.EnvSettings],
) -> str:
    # Round values to protect flash memory: 5 ppm CO2, 0.2°C temp, 1% rh, 20 ppm/h slope.
    parts = [
        _sig_part(co2, lambda v: str(int(round(v / 5.0) * 5))),
        _sig_part(temp, lambda v: f"{round(v * 5) / 5:.1f}"),
        _sig_part(rh, lambda v: str(round(v))),
        trend,
        co2_zone,
    ]
    if stale:
        parts.append("stale")
    if slope_ppm_per_h is not None:
        q_slope = 0 if abs(slope_ppm_per_h) < 40 else int(round(slope_ppm_per_h / 20.0) * 20)
        parts.append(f"s={q_slope}")
    if lang != "en":
        parts.append(f"l={lang}")
    if settings is not None and settings != env_settings.DEFAULTS:
        parts.append(
            f"t={settings.co2_ok_max},{settings.co2_warn},{settings.co2_bad},"
            f"{settings.temp_day_min:g},{settings.temp_day_max:g},"
            f"{settings.rh_min:g},{settings.rh_max:g},{settings.rh_alert_low:g}"
        )
    if any(x is not None for x in (slope_ppm_per_h, settings)) or lang != "en":
        parts.append(_LAYOUT_VERSION)
    return ":".join(parts)


async def push_to_cubic(
    cubic_url: str,
    co2: Optional[float],
    temp: Optional[float],
    rh: Optional[float],
    trend: str = "flat",
    co2_zone: str = "good",
    redis: Optional[Redis] = None,
    stale: bool = False,
    *,
    slope_ppm_per_h: Optional[float] = None,
    history: Optional[Sequence[float]] = None,
    lang: str = "en",
    settings: Optional[env_settings.EnvSettings] = None,
) -> bool:
    """Push air frame to HelloCubic with double buffering and flash-wear deduplication."""
    del history
    if not cubic_url:
        return False

    state_sig = _build_state_sig(
        co2=co2,
        temp=temp,
        rh=rh,
        trend=trend,
        co2_zone=co2_zone,
        stale=stale,
        slope_ppm_per_h=slope_ppm_per_h,
        lang=lang,
        settings=settings,
    )

    return await _push_frame(
        cubic_url,
        state_sig,
        lambda: render_air_frame(
            co2=co2,
            temp=temp,
            rh=rh,
            trend=trend,
            co2_zone=co2_zone,
            stale=stale,
            slope_ppm_per_h=slope_ppm_per_h,
            lang=lang,
            settings=settings,
        ),
        redis,
    )


async def push_status_to_cubic(
    cubic_url: str,
    label: str,
    since: Optional[str] = None,
    redis: Optional[Redis] = None,
    *,
    lang: str = "en",
) -> bool:
    """Replace whatever the display shows with a no-reading frame. Deduped like a
    reading, so a night offline costs one flash write, not one per tick."""
    if not cubic_url:
        return False
    sig = f"status:{label}:{since or ''}"
    if lang != "en":
        sig += f":{lang}:{_LAYOUT_VERSION}"
    return await _push_frame(
        cubic_url,
        sig,
        (lambda: render_status_frame(label, since))
        if lang == "en"
        else (lambda: render_status_frame(label, since, lang=lang)),
        redis,
    )


async def environment_cubic_job(
    session_factory: async_sessionmaker[AsyncSession],
    redis: Optional[Redis] = None,
) -> None:
    """Scheduled task: refresh HelloCubic screen if configured and module is enabled."""
    config = load_config()
    if not config.env_cubic_url:
        return

    async with session_factory() as session:
        enabled = await modules_service.get_enabled_modules(session, redis)
        if not enabled.get("environment"):
            return

        live_state = await live_mod.get_live(session, redis, station_id=config.env_station_id)
        lang = await get_language(session, redis)
        cfg = await env_settings.get_settings(session)

    status = live_state.station.status if live_state is not None else STATUS_NEVER
    _change_log.note("station", "ok" if status == STATUS_ONLINE else status)

    # Offline (or never heard from): the last reading is not the room any more.
    if live_state is None or status not in (STATUS_ONLINE, STATUS_STALE):
        since = None
        if live_state is not None and live_state.station.last_seen_at is not None:
            since = to_local_naive(live_state.station.last_seen_at).strftime("%d.%m %H:%M")
        await push_status_to_cubic(
            config.env_cubic_url,
            "NO DATA" if status == STATUS_NEVER else "OFFLINE",
            since,
            redis,
            lang=lang,
        )
        return

    now = live_state.now
    trend = "flat"
    if now.co2_trend_ppm_per_h is not None:
        if now.co2_trend_ppm_per_h > 150:
            trend = "up"
        elif now.co2_trend_ppm_per_h < -150:
            trend = "down"

    await push_to_cubic(
        cubic_url=config.env_cubic_url,
        co2=now.co2_ppm,
        temp=now.temperature_c,
        rh=now.humidity_pct,
        trend=trend,
        co2_zone=now.co2_zone,
        redis=redis,
        stale=status == STATUS_STALE,
        slope_ppm_per_h=now.co2_trend_ppm_per_h,
        lang=lang,
        settings=cfg,
    )
