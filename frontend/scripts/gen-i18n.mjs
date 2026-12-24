// rust/vitals-core/src/assets/i18n.json -> src/i18n/{ru,en}.json, so one dictionary
// serves both the server and the app. Keys are sorted: a new string is a one-line diff.
import { readFileSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const source = resolve(root, '../rust/vitals-core/src/assets/i18n.json')

for (const [lang, strings] of Object.entries(JSON.parse(readFileSync(source, 'utf8')))) {
  const sorted = Object.fromEntries(Object.keys(strings).sort().map((key) => [key, strings[key]]))
  writeFileSync(resolve(root, `src/i18n/${lang}.json`), JSON.stringify(sorted, null, 2) + '\n')
  console.log(`wrote src/i18n/${lang}.json (${Object.keys(sorted).length} strings)`)
}
