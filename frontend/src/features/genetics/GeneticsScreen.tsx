import { useEffect, useMemo, useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, failText, ok, RequestError } from '@/api/client'
import { FilterRow } from '@/components/controls/Choices'
import { ConfirmButton } from '@/components/controls/ConfirmButton'
import { Disclosure } from '@/components/controls/Disclosure'
import { DomainAlerts } from '@/components/controls/DomainAlerts'
import { Badge, Dot, TextButton } from '@/components/controls/Marks'
import { PrimaryButton } from '@/components/controls/PrimaryButton'
import { Switch } from '@/components/controls/Switch'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { ScreenLink } from '@/components/shell/navigation'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import {
  canEditVariant,
  groupVariants,
  isNavigableScreen,
  isRiskVariant,
  matchesDomainTab,
  matchesGeneticsQuery,
  pickSelectedVariant,
  relatedTone,
  variantTitle,
} from './genetics'
import type { GeneticVariantItem } from './types'
import { useGeneticsView } from './useGeneticsView'
import './genetics.css'

/** Suggested module keys for the free-text impact domain field. */
const GENE_DOMAINS = ['supplements', 'workouts', 'weight', 'glp1', 'labs', 'hrt', 'skincare', 'metabolism', 'system', 'health'] as const

interface VariantDetailProps {
  variant: GeneticVariantItem
  onEdit: (v: GeneticVariantItem) => void
  onDelete: (id: number) => Promise<boolean>
}

function VariantDetail({ variant, onEdit, onDelete }: VariantDetailProps) {
  const { t, tOr } = useT()
  const hasRisk = isRiskVariant(variant)
  const title = variantTitle(variant)
  const domainKey = (variant.impactDomain ?? variant.dom ?? '').trim().toLowerCase()
  const domainLabel = domainKey ? tOr(`app.genetics.domain.${domainKey}`, variant.impactDomain ?? variant.dom ?? '') : ''
  const sourceText = variant.source ? tOr(`app.source.${variant.source}`, variant.source) : ''
  const interp = variant.interpretation ?? variant.interp ?? ''
  const rec = variant.actionNotes ?? variant.action ?? ''
  const related = Array.isArray(variant.related) ? variant.related : []

  return (
    <div className="gen-detail">
      <div className="gen-detail-head">
        <div className="gen-detail-titles">
          <h3 className="gen-detail-gene">{variant.gene}</h3>
          <div className="gen-detail-sub">
            {variant.rsid && <span>{variant.rsid}</span>}
            {variant.genotype && <span className="gen-gt">{variant.genotype}</span>}
          </div>
        </div>
        <Badge tone={hasRisk ? 'bad' : 'violet'}>
          {hasRisk ? t('app.genetics.risk_badge') : t('genetics.info_tag')}
        </Badge>
      </div>

      {variant.impact && <div className="gen-detail-impact">{variant.impact}</div>}

      {interp !== '' && (
        <div className="gen-detail-section">
          <span className="gen-detail-k">{t('genetics.interpretation')}</span>
          <p className="gen-detail-p">{interp}</p>
        </div>
      )}

      {rec !== '' && (
        <div className="gen-detail-rec">
          <span className="gen-detail-k">{t('genetics.recommendation')}</span>
          <p className="gen-detail-p">{rec}</p>
        </div>
      )}

      {related.length > 0 && (
        <div className="gen-detail-section">
          <span className="gen-detail-k">{t('app.genetics.related_title')}</span>
          <div className="gen-related">
            {related.map((item, idx) => {
              const kindLabel = tOr(`app.genetics.kind.${item.kind}`, item.kind)
              const body = (
                <>
                  <Dot tone={relatedTone(item.severity)} />
                  <span className="gen-rel-body">
                    <span className="gen-rel-top">
                      <span className="gen-rel-label">{item.label}</span>
                      <span className="gen-rel-kind">{kindLabel}</span>
                    </span>
                    {item.detail && <span className="gen-rel-detail">{item.detail}</span>}
                  </span>
                  <span className="gen-rel-end">
                    {item.dateIso && <span>{item.dateIso}</span>}
                    {isNavigableScreen(item.screen) && <Icon name="chevR" />}
                  </span>
                </>
              )
              if (isNavigableScreen(item.screen)) {
                return (
                  <ScreenLink key={`${item.kind}-${item.label}-${idx}`} screen={item.screen} className="gen-rel-item">
                    {body}
                  </ScreenLink>
                )
              }
              return (
                <div key={`${item.kind}-${item.label}-${idx}`} className="gen-rel-item">
                  {body}
                </div>
              )
            })}
          </div>
        </div>
      )}

      <div className="gen-meta-grid">
        <span className="gen-detail-k">{t('app.genetics.details_title')}</span>
        {domainLabel !== '' && (
          <div className="gen-meta-row">
            <span>{t('app.genetics.domain_label')}</span>
            <b>{domainLabel}</b>
          </div>
        )}
        {variant.marker && (
          <div className="gen-meta-row">
            <span>{t('app.genetics.marker')}</span>
            <b>{variant.marker}</b>
          </div>
        )}
        {sourceText !== '' && (
          <div className="gen-meta-row">
            <span>{t('app.genetics.source_label')}</span>
            <b>{sourceText}</b>
          </div>
        )}
      </div>

      <div className="gen-detail-acts">
        {canEditVariant(variant) && (
          <TextButton icon="edit" onClick={() => onEdit(variant)}>
            {t('app.genetics.edit_short')}
          </TextButton>
        )}
        <ConfirmButton
          key={variant.id}
          text
          label={t('common.delete')}
          confirmLabel={t('app.confirm_delete_named', { name: title })}
          onConfirm={() => onDelete(variant.id)}
        />
      </div>
    </div>
  )
}

export default function GeneticsScreen() {
  const { t, tOr } = useT()
  const { desktop } = useLayout()
  const view = useGeneticsView()
  const queryClient = useQueryClient()
  const fileInputRef = useRef<HTMLInputElement>(null)

  const [tab, setTab] = useState('all')
  const [query, setQuery] = useState('')
  const [selectedId, setSelectedId] = useState<number | null>(null)
  const [sheetOpen, setSheetOpen] = useState(false)
  const [openDomains, setOpenDomains] = useState<Record<string, boolean>>({})
  const [formOpen, setFormOpen] = useState(false)
  const [editingVariant, setEditingVariant] = useState<GeneticVariantItem | null>(null)
  const [isUploading, setIsUploading] = useState(false)
  const [onlySignificant, setOnlySignificant] = useState(false)

  // Add / edit form fields
  const [gene, setGene] = useState('')
  const [rsid, setRsid] = useState('')
  const [genotype, setGenotype] = useState('')
  const [impact, setImpact] = useState('')
  const [impactDomain, setImpactDomain] = useState('health')
  const [marker, setMarker] = useState('')
  const [interpretation, setInterpretation] = useState('')
  const [actionNotes, setActionNotes] = useState('')

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: ['genetics'] })
  }

  useEffect(() => {
    if (!sheetOpen) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setSheetOpen(false)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [sheetOpen])

  const filtered = useMemo(
    () => view.variants.filter((v) => matchesDomainTab(v, tab) && matchesGeneticsQuery(v, query)),
    [view.variants, tab, query],
  )

  const grouped = useMemo(() => groupVariants(filtered), [filtered])
  const allGrouped = useMemo(() => groupVariants(view.variants), [view.variants])
  const activeVariant = useMemo(
    () => pickSelectedVariant(grouped, selectedId, desktop),
    [grouped, selectedId, desktop],
  )
  const hasQuery = query.trim().length > 0

  const selectVariant = (id: number) => {
    setSelectedId(id)
    if (!desktop) setSheetOpen(true)
  }

  const openAddForm = () => {
    setEditingVariant(null)
    setGene('')
    setRsid('')
    setGenotype('')
    setImpact('')
    setImpactDomain('health')
    setMarker('')
    setInterpretation('')
    setActionNotes('')
    setFormOpen(true)
  }

  const openEditForm = (v: GeneticVariantItem) => {
    setEditingVariant(v)
    setGene(v.gene)
    setRsid(v.rsid ?? '')
    setGenotype(v.genotype ?? v.gt ?? '')
    setImpact(v.impact ?? '')
    setImpactDomain(v.impactDomain ?? v.dom ?? 'health')
    setMarker(v.marker ?? '')
    setInterpretation(v.interpretation ?? v.interp ?? '')
    setActionNotes(v.actionNotes ?? v.action ?? '')
    setSheetOpen(false)
    setFormOpen(true)
  }

  const toggleDomain = (domain: string) => {
    setOpenDomains((prev) => ({ ...prev, [domain]: !prev[domain] }))
  }

  const handleFileChange = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0]
    if (!file) return
    setIsUploading(true)
    try {
      const fd = new FormData()
      fd.append('file', file)
      const res = await fetch(`/api/v1/genetics/upload?only_interpreted=${onlySignificant}`, {
        method: 'POST',
        body: fd,
        credentials: 'same-origin',
      })
      if (!res.ok) throw new RequestError(res.status)
      const data = await res.json()
      toast(t('genetics.toast_imported', { imported: data.imported, markers: data.markers }), { icon: 'pulse' })
      refresh()
    } catch (err) {
      toast(failText(err, t('genetics.error_upload')), { icon: 'warn' })
    } finally {
      setIsUploading(false)
      if (fileInputRef.current) fileInputRef.current.value = ''
    }
  }

  const handleSaveVariant = async (): Promise<boolean> => {
    if (!gene.trim()) {
      toast(t('genetics.gene_required'), { icon: 'warn' })
      return false
    }
    try {
      await ok(api.POST('/api/v1/genetics/variants', {
        body: {
          gene: gene.trim(),
          rsid: rsid.trim() || null,
          genotype: genotype.trim() || null,
          marker: marker.trim() || null,
          impact: impact.trim() || null,
          impactDomain: impactDomain.trim() || null,
          interpretation: interpretation.trim() || null,
          actionNotes: actionNotes.trim() || null,
        },
      }))
      toast(t('common.saved'))
      setFormOpen(false)
      setEditingVariant(null)
      refresh()
      return true
    } catch (err) {
      toast(failText(err, t('genetics.error_save')), { icon: 'warn' })
      return false
    }
  }

  const handleDeleteVariant = async (id: number): Promise<boolean> => {
    try {
      await ok(api.DELETE('/api/v1/genetics/variants/{variant_id}', { params: { path: { variant_id: id } } }))
      toast(t('common.deleted'))
      if (selectedId === id) setSelectedId(null)
      setSheetOpen(false)
      refresh()
      return true
    } catch (err) {
      toast(failText(err, t('genetics.error_delete')), { icon: 'warn' })
      return false
    }
  }

  const renderRow = (v: GeneticVariantItem, compact: boolean) => {
    const selected = activeVariant?.id === v.id
    const hasRisk = isRiskVariant(v)
    return (
      <button
        key={v.id}
        type="button"
        className={cx('gen-item', compact && 'compact', selected && 'sel')}
        onClick={() => selectVariant(v.id)}
        aria-pressed={desktop ? selected : undefined}
      >
        <Dot tone={hasRisk ? 'bad' : 'cool'} />
        <span className="gen-item-main">
          <span className="gen-item-top">
            <span className="gen-gene">{v.gene}</span>
            {v.rsid && <span className="gen-rsid">{v.rsid}</span>}
            {v.genotype && <span className="gen-gt">{v.genotype}</span>}
          </span>
          {v.impact && <span className="gen-item-impact">{v.impact}</span>}
        </span>
        <span className="gen-item-end">
          <Icon name="chevR" className="gen-item-chev" />
        </span>
      </button>
    )
  }

  const actionControls = (
    <>
      <Switch checked={onlySignificant} onChange={setOnlySignificant}>
        {t('app.genetics.only_significant')}
      </Switch>
      <TextButton icon="upload" onClick={() => fileInputRef.current?.click()} disabled={isUploading}>
        {isUploading ? t('genetics.uploading') : t('genetics.import_vcf')}
      </TextButton>
      <TextButton icon="plus" onClick={openAddForm}>
        {t('common.add')}
      </TextButton>
    </>
  )

  return (
    <>
      <input
        ref={fileInputRef}
        type="file"
        accept=".vcf,.txt"
        hidden
        onChange={handleFileChange}
      />

      <TopBar title={t('nav.genetics')} />
      <Mast screen="genetics" actions={<div className="gen-acts">{actionControls}</div>} />

      <Headline title={t('nav.genetics')}>
        <div className="genetics-hero">
          <div className="big">{view.count}</div>
          <div className="side">
            <div className="genetics-hero-badges">
              <Badge tone="violet">{t('genetics.interpreted')}</Badge>
              {allGrouped.riskCount > 0 && (
                <Badge tone="bad">{t('app.genetics.risk_count', { n: allGrouped.riskCount })}</Badge>
              )}
            </div>
            <span className="sub">{t('genetics.profile_summary', { n: view.count })}</span>
          </div>
        </div>
      </Headline>

      {!view.empty && <div className="gen-acts-m">{actionControls}</div>}
      <DomainAlerts domain="genetics" />

      {view.empty ? (
        <div className="gen-empty-box">
          <div className="gen-empty-icon">
            <Icon name="dna" />
          </div>
          <div>
            <h3 className="gen-empty-title">{t('genetics.empty_title')}</h3>
            <p className="gen-empty-sub">{t('genetics.empty_sub')}</p>
          </div>
          <div className="gen-empty-acts">
            <Switch checked={onlySignificant} onChange={setOnlySignificant}>
              {t('app.genetics.only_significant')}
            </Switch>
            <PrimaryButton onPress={async () => { fileInputRef.current?.click(); return true }}>
              {t('genetics.import_vcf')}
            </PrimaryButton>
            <TextButton onClick={openAddForm}>
              {t('genetics.add_variant')}
            </TextButton>
          </div>
        </div>
      ) : (
        <>
          <div className="gen-filter-wrap">
            <input
              type="search"
              className="input gen-search"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder={t('app.genetics.search_ph')}
              aria-label={t('app.genetics.search_ph')}
            />
            <FilterRow
              value={tab}
              onChange={setTab}
              options={[
                { id: 'all', label: `${t('genetics.tab_all')} ${view.variants.length}` },
                { id: 'supplements', label: t('genetics.tab_supplements') },
                { id: 'workouts', label: t('genetics.tab_workouts') },
                { id: 'health', label: t('genetics.tab_health') },
              ]}
            />
          </div>

          {filtered.length === 0 ? (
            <div className="empty">
              <Icon name="dna" />
              <p>{t('app.genetics.search_empty')}</p>
            </div>
          ) : (
            <div className="grid gen-grid">
              <div className="c7 gen-list-col">
                {grouped.riskGroups.map((group) => (
                  <section key={group.domain} className="gen-group">
                    <h2 className="gen-group-h">
                      <span>{tOr(`app.genetics.group.${group.domain}`, group.domain)}</span>
                      <span className="gen-group-n num">{group.variants.length}</span>
                    </h2>
                    <div className="gen-rows">
                      {group.variants.map((v) => renderRow(v, false))}
                    </div>
                  </section>
                ))}

                {grouped.otherGroups.length > 0 && (
                  <div className="gen-other">
                    {grouped.riskGroups.length > 0 && (
                      <h2 className="gen-other-h">{t('app.genetics.other_title')}</h2>
                    )}
                    {grouped.otherGroups.map((group) => {
                      const isOpen = hasQuery || Boolean(openDomains[group.domain])
                      return (
                        <Disclosure
                          key={group.domain}
                          open={isOpen}
                          onToggle={() => toggleDomain(group.domain)}
                          title={tOr(`app.genetics.domain.${group.domain}`, group.domain)}
                          count={group.variants.length}
                        >
                          <div className="disc-body">
                            <div className="gen-rows">
                              {group.variants.map((v) => renderRow(v, true))}
                            </div>
                          </div>
                        </Disclosure>
                      )
                    })}
                  </div>
                )}
              </div>

              <div className="c5">
                <div className="gen-side sticky">
                  <div className="panel">
                    {activeVariant ? (
                      <VariantDetail
                        key={activeVariant.id}
                        variant={activeVariant}
                        onEdit={openEditForm}
                        onDelete={handleDeleteVariant}
                      />
                    ) : (
                      <div className="empty">
                        <Icon name="dna" />
                        <p>{t('app.genetics.select_prompt')}</p>
                      </div>
                    )}
                  </div>
                </div>
              </div>
            </div>
          )}
        </>
      )}

      {/* Mobile detail sheet */}
      {!desktop && sheetOpen && activeVariant && (
        <>
          <div className="gen-sheet-scrim" onClick={() => setSheetOpen(false)} />
          <div className="gen-sheet" role="dialog" aria-modal="true" aria-label={variantTitle(activeVariant)}>
            <div className="sheet-grab" aria-hidden="true"><i /></div>
            <div className="sheet-head">
              <h3>{variantTitle(activeVariant)}</h3>
              <button type="button" className="ibtn" onClick={() => setSheetOpen(false)} aria-label={t('common.close')}>
                <Icon name="x" />
              </button>
            </div>
            <div className="gen-sheet-body">
              <VariantDetail
                key={activeVariant.id}
                variant={activeVariant}
                onEdit={openEditForm}
                onDelete={handleDeleteVariant}
              />
            </div>
          </div>
        </>
      )}

      {/* Modal: Add / Edit Variant */}
      {formOpen && (
        <div className="hrt-form-modal">
          <div className="hrt-form-box">
            <div className="hrt-form-head">
              <h3 className="lab-modal-title">
                {editingVariant ? t('app.genetics.edit_variant') : t('genetics.add_variant')}
              </h3>
              <button
                type="button"
                className="ibtn"
                onClick={() => { setFormOpen(false); setEditingVariant(null) }}
                aria-label={t('common.close')}
              >
                <Icon name="x" />
              </button>
            </div>
            <div className="gen-modal-form">
              <label className="field">
                <span className="flabel">{t('genetics.gene_label')}</span>
                <input className="input" placeholder={t('genetics.gene_ph')} value={gene} onChange={(e) => setGene(e.target.value)} />
              </label>
              <div className="gen-modal-grid2">
                <label className="field">
                  <span className="flabel">{t('genetics.rsid_label')}</span>
                  <input
                    className="input"
                    placeholder={t('genetics.rsid_ph')}
                    value={rsid}
                    readOnly={editingVariant !== null}
                    onChange={(e) => setRsid(e.target.value)}
                  />
                  {editingVariant !== null && <span className="gen-hint">{t('app.genetics.edit_rsid_hint')}</span>}
                </label>
                <label className="field">
                  <span className="flabel">{t('genetics.genotype')}</span>
                  <input className="input" placeholder={t('genetics.genotype_ph')} value={genotype} onChange={(e) => setGenotype(e.target.value)} />
                </label>
              </div>
              <label className="field">
                <span className="flabel">{t('genetics.impact_domain')}</span>
                <input className="input" list="gen-domains" value={impactDomain} onChange={(e) => setImpactDomain(e.target.value)} />
                <datalist id="gen-domains">
                  {GENE_DOMAINS.map((d) => (
                    <option key={d} value={d} />
                  ))}
                </datalist>
                <span className="gen-hint">{t('app.genetics.domain_hint')}</span>
              </label>
              <label className="field">
                <span className="flabel">{t('app.genetics.marker')}</span>
                <input className="input" placeholder="sample_marker_slug" value={marker} onChange={(e) => setMarker(e.target.value)} />
                <span className="gen-hint">{t('app.genetics.marker_hint')}</span>
              </label>
              <label className="field">
                <span className="flabel">{t('genetics.impact_summary')}</span>
                <input className="input" placeholder={t('genetics.impact_ph')} value={impact} onChange={(e) => setImpact(e.target.value)} />
              </label>
              <label className="field">
                <span className="flabel">{t('genetics.interpretation_label')}</span>
                <textarea className="input" rows={2} placeholder={t('genetics.interpretation_ph')} value={interpretation} onChange={(e) => setInterpretation(e.target.value)} />
              </label>
              <label className="field">
                <span className="flabel">{t('genetics.action_notes_label')}</span>
                <input className="input" placeholder={t('genetics.action_notes_ph')} value={actionNotes} onChange={(e) => setActionNotes(e.target.value)} />
              </label>
              <PrimaryButton className="btn grow" onPress={handleSaveVariant}>
                {t('common.save')}
              </PrimaryButton>
            </div>
          </div>
        </div>
      )}
    </>
  )
}
