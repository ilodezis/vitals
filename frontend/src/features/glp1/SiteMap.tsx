import { useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from 'react'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { parseIsoDate, shortDate } from '@/lib/dates'
import { formatCompact } from '@/lib/format'
import {
  ABDOMEN_NAVEL,
  ABDOMEN_OUTER,
  MAP_HEIGHT,
  MAP_WIDTH,
  PAIRED_AREAS,
  SITE_ZONES,
  clampPointToZone,
  defaultZoneForInjections,
  formatInjectionSite,
  siteToZone,
  suggestZonePoint,
  zoneHistoryPoints,
  type PlottedInjection,
} from './sites'
import type { Injection, SiteSpot, SiteZone } from './types'
import './siteMap.css'

const px = (nx: number) => nx * MAP_WIDTH
const py = (ny: number) => ny * MAP_HEIGHT

/** Builds an SVG path for an ellipse so we can punch the navel exclusion ring out
 *  using fill-rule="evenodd". */
function ellipsePath(cx: number, cy: number, rx: number, ry: number): string {
  return `M ${cx - rx} ${cy} a ${rx} ${ry} 0 1 0 ${rx * 2} 0 a ${rx} ${ry} 0 1 0 ${-rx * 2} 0 Z`
}

function ZoneAnatomy({ zone, leftLabel, rightLabel }: { zone: SiteZone; leftLabel: string; rightLabel: string }) {
  if (zone === 'abdomen') {
    const outer = ellipsePath(px(ABDOMEN_OUTER.cx), py(ABDOMEN_OUTER.cy), px(ABDOMEN_OUTER.rx), py(ABDOMEN_OUTER.ry))
    const navel = ellipsePath(px(ABDOMEN_NAVEL.cx), py(ABDOMEN_NAVEL.cy), px(ABDOMEN_NAVEL.rx), py(ABDOMEN_NAVEL.ry))
    return (
      <g className="smap-anatomy" aria-hidden="true">
        {/* Neutral / athletic torso silhouette: slightly broader ribs tapering gently to waist and hips */}
        <path
          className="smap-body"
          d="M 36 8 C 38 42, 42 74, 43 108 C 44 138, 43 166, 48 196"
        />
        <path
          className="smap-body"
          d="M 204 8 C 202 42, 198 74, 197 108 C 196 138, 197 166, 192 196"
        />
        {/* Subtle costal arch (lower ribcage) and iliac V-line for orientation */}
        <path className="smap-cue" d="M 56 32 Q 88 18, 120 26 Q 152 18, 184 32" />
        <path className="smap-cue" d="M 54 166 Q 88 184, 120 190 Q 152 184, 186 166" />
        {/* Midline (linea alba), broken cleanly around the navel ring */}
        <line className="smap-axis" x1={120} y1={32} x2={120} y2={72} />
        <line className="smap-axis" x1={120} y1={128} x2={120} y2={182} />

        {/* Safe subcutaneous region (annulus around the navel) */}
        <path className="smap-safe" d={`${outer} ${navel}`} fillRule="evenodd" />
        <ellipse
          className="smap-safe-edge"
          cx={px(ABDOMEN_OUTER.cx)}
          cy={py(ABDOMEN_OUTER.cy)}
          rx={px(ABDOMEN_OUTER.rx)}
          ry={py(ABDOMEN_OUTER.ry)}
        />
        {/* Navel exclusion ring (~5 cm safety margin) */}
        <ellipse
          className="smap-nozone"
          cx={px(ABDOMEN_NAVEL.cx)}
          cy={py(ABDOMEN_NAVEL.cy)}
          rx={px(ABDOMEN_NAVEL.rx)}
          ry={py(ABDOMEN_NAVEL.ry)}
        />
        {/* Navel mark */}
        <path className="smap-navel" d="M 116 98.5 Q 120 95, 124 98.5" />
        <path className="smap-navel" d="M 117.5 102 Q 120 104.5, 122.5 102" />

        {/* Mirror / first-person orientation labels */}
        <text className="smap-side" x={16} y={104} textAnchor="middle">
          {leftLabel}
        </text>
        <text className="smap-side" x={224} y={104} textAnchor="middle">
          {rightLabel}
        </text>
      </g>
    )
  }

  if (zone === 'thigh') {
    const { left, right } = PAIRED_AREAS.thigh
    return (
      <g className="smap-anatomy" aria-hidden="true">
        <path className="smap-cue" d="M 38 14 Q 120 26, 202 14" />
        {/* Left thigh */}
        <path className="smap-body" d="M 38 14 C 36 66, 40 124, 48 188" />
        <path className="smap-body" d="M 112 28 C 109 84, 102 138, 96 188" />
        <path className="smap-cue" d="M 54 182 Q 72 189, 90 182" />
        {/* Right thigh */}
        <path className="smap-body" d="M 202 14 C 204 66, 200 124, 192 188" />
        <path className="smap-body" d="M 128 28 C 131 84, 138 138, 144 188" />
        <path className="smap-cue" d="M 150 182 Q 168 189, 186 182" />

        <ellipse className="smap-safe smap-safe-edge" cx={px(left.cx)} cy={py(left.cy)} rx={px(left.rx)} ry={py(left.ry)} />
        <ellipse className="smap-safe smap-safe-edge" cx={px(right.cx)} cy={py(right.cy)} rx={px(right.rx)} ry={py(right.ry)} />

        <text className="smap-side" x={18} y={104} textAnchor="middle">
          {leftLabel}
        </text>
        <text className="smap-side" x={222} y={104} textAnchor="middle">
          {rightLabel}
        </text>
      </g>
    )
  }

  const { left, right } = PAIRED_AREAS.arm
  return (
    <g className="smap-anatomy" aria-hidden="true">
      {/* Left upper arm */}
      <path className="smap-body" d="M 44 26 Q 68 12, 94 34" />
      <path className="smap-body" d="M 44 26 C 34 60, 36 118, 46 184" />
      <path className="smap-body" d="M 94 34 C 98 76, 96 128, 90 184" />
      {/* Right upper arm */}
      <path className="smap-body" d="M 146 34 Q 172 12, 196 26" />
      <path className="smap-body" d="M 196 26 C 206 60, 204 118, 194 184" />
      <path className="smap-body" d="M 146 34 C 142 76, 144 128, 150 184" />

      <ellipse className="smap-safe smap-safe-edge" cx={px(left.cx)} cy={py(left.cy)} rx={px(left.rx)} ry={py(left.ry)} />
      <ellipse className="smap-safe smap-safe-edge" cx={px(right.cx)} cy={py(right.cy)} rx={px(right.rx)} ry={py(right.ry)} />

      <text className="smap-side" x={18} y={104} textAnchor="middle">
        {leftLabel}
      </text>
      <text className="smap-side" x={222} y={104} textAnchor="middle">
        {rightLabel}
      </text>
    </g>
  )
}

interface SiteMapBaseProps {
  injections: readonly Injection[]
  today: Date
  siteLabels?: Record<string, string>
  /** Compact height variant (used in inline edit rows). */
  compact?: boolean
}

export interface SiteMapPickerProps extends SiteMapBaseProps {
  mode: 'picker'
  /** Active spot if placed; null when the user has not tapped yet. */
  value: SiteSpot | null
  onChange: (spot: SiteSpot | null) => void
  /** Initial zone when value is null; defaults to the user's most recent zone (or abdomen). */
  initialZone?: SiteZone
  /** Allow clearing the placed spot (e.g. in edit forms where site is optional). */
  allowClear?: boolean
}

export interface SiteMapViewProps extends SiteMapBaseProps {
  mode: 'view'
}

export type SiteMapProps = SiteMapPickerProps | SiteMapViewProps

export function SiteMap(props: SiteMapProps) {
  const { injections, today, siteLabels, compact = false } = props
  const { t, tOr, lang } = useT()

  const inferredZone = useMemo(
    () => (props.mode === 'picker' ? props.value?.zone ?? props.initialZone ?? defaultZoneForInjections(injections) : defaultZoneForInjections(injections)),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- initial inference only
    [],
  )
  const [zone, setZone] = useState<SiteZone>(inferredZone)
  const activeZone = props.mode === 'picker' && props.value !== null ? props.value.zone : zone

  const history = useMemo(
    () => zoneHistoryPoints(activeZone, injections, today, parseIsoDate, 10),
    [activeZone, injections, today],
  )

  const suggested = useMemo(
    () => suggestZonePoint(activeZone, injections, today, parseIsoDate),
    [activeZone, injections, today],
  )

  // Latest injection in the active zone (even if it is a legacy row without coordinates).
  const latestInZone = useMemo(
    () => injections.find((inj) => siteToZone(inj.site) === activeZone) ?? null,
    [activeZone, injections],
  )

  const [inspectedKey, setInspectedKey] = useState<string | null>(null)
  const [dragging, setDragging] = useState(false)
  const svgRef = useRef<SVGSVGElement>(null)

  const spotKey = (p: PlottedInjection, idx: number) => `${p.id ?? p.dateIso}-${idx}`
  const inspected = useMemo(() => {
    if (inspectedKey === null) return null
    return history.find((p, i) => spotKey(p, i) === inspectedKey) ?? null
  }, [history, inspectedKey])

  const selectZone = (next: SiteZone) => {
    setZone(next)
    setInspectedKey(null)
    if (props.mode === 'picker' && props.value !== null && props.value.zone !== next) {
      // Moving to a different body area clears the previous zone's point so the user
      // deliberately taps on the new diagram instead of saving stale coordinates.
      props.onChange(null)
    }
  }

  const placeFromClient = (clientX: number, clientY: number) => {
    if (props.mode !== 'picker') return
    const svg = svgRef.current
    if (svg === null) return
    const rect = svg.getBoundingClientRect()
    if (rect.width <= 0 || rect.height <= 0) return
    const rawX = (clientX - rect.left) / rect.width
    const rawY = (clientY - rect.top) / rect.height
    props.onChange(clampPointToZone(activeZone, rawX, rawY))
  }

  const handlePointerDown = (e: PointerEvent<HTMLDivElement>) => {
    if (props.mode !== 'picker') return
    if (e.button !== 0 && e.pointerType === 'mouse') return
    placeFromClient(e.clientX, e.clientY)
    if (e.pointerType === 'mouse') {
      e.currentTarget.setPointerCapture(e.pointerId)
      setDragging(true)
    }
  }

  const handlePointerMove = (e: PointerEvent<HTMLDivElement>) => {
    if (props.mode !== 'picker' || !dragging) return
    placeFromClient(e.clientX, e.clientY)
  }

  const handlePointerUp = (e: PointerEvent<HTMLDivElement>) => {
    if (!dragging) return
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId)
    }
    setDragging(false)
  }

  const handleKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (props.mode !== 'picker') return
    const step = e.shiftKey ? 0.1 : 0.045
    const base = props.value ?? suggested
    if (e.key === 'ArrowLeft') {
      e.preventDefault()
      props.onChange(clampPointToZone(activeZone, base.x - step, base.y))
    } else if (e.key === 'ArrowRight') {
      e.preventDefault()
      props.onChange(clampPointToZone(activeZone, base.x + step, base.y))
    } else if (e.key === 'ArrowUp') {
      e.preventDefault()
      props.onChange(clampPointToZone(activeZone, base.x, base.y - step))
    } else if (e.key === 'ArrowDown') {
      e.preventDefault()
      props.onChange(clampPointToZone(activeZone, base.x, base.y + step))
    } else if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault()
      if (props.value === null) props.onChange(suggested)
    } else if ((e.key === 'Backspace' || e.key === 'Delete') && props.allowClear) {
      e.preventDefault()
      props.onChange(null)
    }
  }

  const zoneTitle = t(`app.glp1.zone.${activeZone}`)
  const suggestedText = formatInjectionSite(suggested.site, suggested.x, suggested.y, t, tOr, siteLabels)
  const selectedValue = props.mode === 'picker' ? props.value : null
  const selectedText =
    selectedValue !== null
      ? formatInjectionSite(selectedValue.site, selectedValue.x, selectedValue.y, t, tOr, siteLabels)
      : null

  // Hide the dashed suggestion ring if the user placed their pin right on top of it.
  const showSuggestionRing =
    selectedValue === null || Math.hypot(selectedValue.x - suggested.x, selectedValue.y - suggested.y) > 0.065

  const ageLabel = (days: number) => (days === 0 ? t('app.glp1.map_today_short') : t('app.glp1.map_days_ago', { n: days }))

  // Draw oldest first so the freshest injection sits cleanly on top.
  const orderedHistory = [...history].reverse()

  return (
    <div className={cx('smap', compact && 'smap-compact')}>
      <div className="smap-zones" role="group" aria-label={t('app.glp1.map_zone_label')}>
        {SITE_ZONES.map((z) => (
          <button
            key={z}
            type="button"
            className={cx('smap-zbtn', activeZone === z && 'on')}
            aria-pressed={activeZone === z}
            onClick={() => selectZone(z)}
          >
            {t(`app.glp1.zone.${z}`)}
          </button>
        ))}
      </div>

      <div
        className={cx('smap-stage', props.mode === 'picker' && 'is-picker', dragging && 'is-dragging')}
        tabIndex={props.mode === 'picker' ? 0 : undefined}
        role={props.mode === 'picker' ? 'application' : undefined}
        aria-label={
          props.mode === 'picker'
            ? t('app.glp1.map_aria_picker', { zone: zoneTitle })
            : undefined
        }
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={handlePointerUp}
        onPointerCancel={handlePointerUp}
        onKeyDown={handleKeyDown}
      >
        <div className="smap-frame">
          <svg
            ref={svgRef}
            className="smap-svg"
            viewBox={`0 0 ${MAP_WIDTH} ${MAP_HEIGHT}`}
            fill="none"
            role={props.mode === 'view' ? 'img' : undefined}
            aria-label={props.mode === 'view' ? t('app.glp1.map_aria_view', { zone: zoneTitle }) : undefined}
            aria-hidden={props.mode === 'picker' ? true : undefined}
          >
          <ZoneAnatomy
            zone={activeZone}
            leftLabel={t('app.glp1.side_left')}
            rightLabel={t('app.glp1.side_right')}
          />

          {/* Recent injections in this zone */}
          {orderedHistory.map((pt, revIdx) => {
            const origIdx = history.length - 1 - revIdx
            const key = spotKey(pt, origIdx)
            const isInspected = inspectedKey === key
            const cxPos = px(pt.x)
            const cyPos = py(pt.y)
            const r = pt.recent ? 5.5 : 4.2
            const showAge = origIdx < 2
            const labelAbove = cyPos > 34
            return (
              <g key={key} className="smap-hist">
                {pt.recent && (
                  <circle cx={cxPos} cy={cyPos} r={10.5} stroke="var(--violet)" strokeOpacity={0.32} strokeWidth={1.25} />
                )}
                {isInspected && (
                  <circle cx={cxPos} cy={cyPos} r={11.5} stroke="var(--accent)" strokeWidth={1.6} />
                )}
                <circle
                  cx={cxPos}
                  cy={cyPos}
                  r={r}
                  fill={isInspected ? 'var(--accent)' : 'var(--violet)'}
                  fillOpacity={isInspected ? 1 : pt.opacity}
                />
                {showAge && (
                  <text
                    className="smap-age"
                    x={cxPos}
                    y={labelAbove ? cyPos - 11 : cyPos + 17}
                    textAnchor="middle"
                  >
                    {ageLabel(pt.ageDays)}
                  </text>
                )}
              </g>
            )
          })}

          {/* Suggested next spot */}
          {showSuggestionRing && (
            <g className="smap-sug">
              <circle
                cx={px(suggested.x)}
                cy={py(suggested.y)}
                r={9.5}
                fill="rgba(188, 164, 220, 0.08)"
                stroke="var(--violet)"
                strokeWidth={1.5}
                strokeDasharray="3 3"
              />
              <circle cx={px(suggested.x)} cy={py(suggested.y)} r={2} fill="var(--violet)" fillOpacity={0.7} />
            </g>
          )}

          {/* Active placed pin in picker mode */}
          {selectedValue !== null && (
            <g className="smap-pin" style={{ transform: `translate(${px(selectedValue.x)}px, ${py(selectedValue.y)}px)` }}>
              <circle r={13} fill="var(--accent)" fillOpacity={0.18} />
              <circle r={6.5} fill="var(--accent)" stroke="var(--bg-deep)" strokeWidth={1.5} />
              <circle r={2} fill="var(--accent-ink)" />
            </g>
          )}
        </svg>

          {/* Native interactive hit targets in view mode for accessible tap/hover/focus inspection */}
          {props.mode === 'view' && history.length > 0 && (
            <div className="smap-hits">
              {history.map((pt, idx) => {
                const key = spotKey(pt, idx)
                const active = inspectedKey === key
                const label = formatInjectionSite(pt.site, pt.x, pt.y, t, tOr, siteLabels)
                const dose = `${formatCompact(pt.doseMg, lang, 3)} ${t('app.unit.mg')}`
                return (
                  <button
                    key={key}
                    type="button"
                    className={cx('smap-hit', active && 'on')}
                    style={{ left: `${pt.x * 100}%`, top: `${pt.y * 100}%` }}
                    aria-pressed={active}
                    aria-label={t('app.glp1.map_selected_spot', {
                      date: shortDate(pt.date, lang),
                      dose,
                      spot: label,
                    })}
                    onMouseEnter={() => setInspectedKey(key)}
                    onMouseLeave={() => setInspectedKey((cur) => (cur === key ? null : cur))}
                    onFocus={() => setInspectedKey(key)}
                    onClick={() => setInspectedKey((cur) => (cur === key ? null : key))}
                  />
                )
              })}
            </div>
          )}
        </div>
      </div>

      {props.mode === 'picker' ? (
        <>
          <div className="smap-foot">
            {selectedText !== null ? (
              <>
                <span className="smap-picked">
                  <i className="smap-dot-accent" aria-hidden="true" />
                  {selectedText}
                </span>
                {props.allowClear && (
                  <button type="button" className="smap-link" onClick={() => props.onChange(null)}>
                    {t('app.glp1.map_clear_spot')}
                  </button>
                )}
              </>
            ) : (
              <>
                <span className="smap-hint">{t('app.glp1.map_tap_hint')}</span>
                <button
                  type="button"
                  className="smap-chip"
                  onClick={() => props.onChange(suggested)}
                  aria-label={`${t('app.glp1.map_use_suggested')}: ${suggestedText}`}
                >
                  {t('app.glp1.map_use_suggested')}
                </button>
              </>
            )}
          </div>
          <div className="smap-subline">
            <div className="smap-legend">
              <span>
                <i className="smap-dot-sug" aria-hidden="true" />
                {t('app.glp1.map_next_legend')}
              </span>
              <span>
                <i className="smap-dot-accent" aria-hidden="true" />
                {t('app.glp1.map_picked_legend')}
              </span>
            </div>
            <span className="smap-sides-note">{t('app.glp1.map_sides_note')}</span>
          </div>
        </>
      ) : (
        <div className="smap-meta">
          <div className="smap-readout" aria-live="polite">
            {inspected !== null ? (
              <span className="smap-picked">
                <i className="smap-dot-accent" aria-hidden="true" />
                {t('app.glp1.map_selected_spot', {
                  date: shortDate(inspected.date, lang),
                  dose: `${formatCompact(inspected.doseMg, lang, 3)} ${t('app.unit.mg')}`,
                  spot: formatInjectionSite(inspected.site, inspected.x, inspected.y, t, tOr, siteLabels),
                })}
              </span>
            ) : (
              <span className="smap-sug-line">
                <i className="smap-dot-sug" aria-hidden="true" />
                {t('app.glp1.map_suggested_label', { spot: suggestedText })}
              </span>
            )}
          </div>
          <div className="smap-subline">
            {history.length === 0 ? (
              <span className="smap-hint">
                {latestInZone !== null
                  ? t('app.glp1.map_last_shot', {
                      date: shortDate(parseIsoDate(latestInZone.dateIso), lang),
                      spot: formatInjectionSite(latestInZone.site, latestInZone.siteX, latestInZone.siteY, t, tOr, siteLabels),
                    })
                  : t('app.glp1.map_no_points')}
              </span>
            ) : (
              <div className="smap-legend">
                <span>
                  <i className="smap-dot-hist" aria-hidden="true" />
                  {t('app.glp1.map_recent_legend')}
                </span>
                <span>
                  <i className="smap-dot-sug" aria-hidden="true" />
                  {t('app.glp1.map_next_legend')}
                </span>
              </div>
            )}
            <span className="smap-sides-note">{t('app.glp1.map_sides_note')}</span>
          </div>
        </div>
      )}
    </div>
  )
}
