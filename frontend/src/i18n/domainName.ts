import type { I18n } from './context'

/** A data domain by name. Usually that is its section's; the lab values and the doctors' reports share
 *  one section, so each goes by its own. */
export function domainName({ t, tOr }: Pick<I18n, 't' | 'tOr'>, domain: string): string {
  if (domain === 'labs' || domain === 'medical') return t(`app.domain.${domain}`)
  return tOr(`nav.${domain}`, tOr(`app.domain.${domain}`, tOr(`enum.domain.${domain}`, domain)))
}
