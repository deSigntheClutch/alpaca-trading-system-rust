/**
 * The portfolio page's calls (#117). Same-origin `/api/portfolio/*`: in dev Next
 * rewrites it to the axum bin on :8080, in prod the bin serves both.
 *
 * Every type is generated from `src/domain/portfolio.rs` by ts-rs, so a renamed
 * field fails `tsc` instead of rendering `undefined`.
 *
 * `NEXT_PUBLIC_USE_FIXTURES=true` swaps every call for synthetic data built in the
 * browser (`fixtures.ts`), exactly like the backtest page's `api/client.ts`. The
 * flag is inlined at build time, so a static export bakes the choice in.
 */
import type { PortfolioResult } from '@/bindings/PortfolioResult'
import type { PortfolioRunRequest } from '@/bindings/PortfolioRunRequest'
import type { PortfolioRunSummary } from '@/bindings/PortfolioRunSummary'
import type { StrategySpec } from '@/bindings/StrategySpec'
import type { UniverseSymbol } from '@/bindings/UniverseSymbol'
import { fixtureRun, fixtureRunById, fixtureRuns, fixtureStrategies, fixtureUniverse } from './fixtures'

const USE_FIXTURES = process.env.NEXT_PUBLIC_USE_FIXTURES === 'true'
export const usingFixtures = USE_FIXTURES

/**
 * Timestamps are Rust `i64`, which ts-rs types as `bigint`. serde writes them as a
 * plain JSON number, so at runtime they are `number`. Every read goes through this,
 * which is correct for both and keeps bigint arithmetic out of the components.
 */
export const ms = (t: bigint | number): number => Number(t)

/**
 * Error bodies from the portfolio API are `{ "error": "..." }`. Show that text
 * rather than the raw JSON, so a 400 reads as "no bars for XYZ" in the page.
 */
async function json<T>(res: Response): Promise<T> {
  if (!res.ok) {
    const body = await res.text().catch(() => '')
    let message = body.slice(0, 300)
    try {
      const parsed: unknown = JSON.parse(body)
      if (parsed && typeof parsed === 'object' && 'error' in parsed && typeof parsed.error === 'string') {
        message = parsed.error
      }
    } catch {
      // not JSON: keep the text
    }
    throw new Error(`HTTP ${res.status}${message ? `: ${message}` : ''}`)
  }
  return res.json() as Promise<T>
}

/**
 * The engine emits days in session order; sort anyway, because the chart refuses
 * unsorted times and the scrubber's index must mean the same day as the chart's.
 */
function normalise(r: PortfolioResult): PortfolioResult {
  return { ...r, days: [...r.days].sort((a, b) => ms(a.ts) - ms(b.ts)) }
}

export async function fetchStrategies(): Promise<StrategySpec[]> {
  if (USE_FIXTURES) return fixtureStrategies()
  return json<StrategySpec[]>(await fetch('/api/portfolio/strategies'))
}

export async function fetchUniverse(): Promise<UniverseSymbol[]> {
  if (USE_FIXTURES) return fixtureUniverse()
  return json<UniverseSymbol[]>(await fetch('/api/portfolio/universe'))
}

/** Synchronous on the server (a few seconds at most), so no polling here. */
export async function runPortfolio(req: PortfolioRunRequest): Promise<PortfolioResult> {
  if (USE_FIXTURES) return normalise(fixtureRun(req))
  const res = await fetch('/api/portfolio/run', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  })
  return normalise(await json<PortfolioResult>(res))
}

/** Past runs, newest first (sorted here too, so the order does not depend on the server). */
export async function listRuns(): Promise<PortfolioRunSummary[]> {
  const rows = USE_FIXTURES ? fixtureRuns() : await json<PortfolioRunSummary[]>(await fetch('/api/portfolio/runs'))
  return [...rows].sort((a, b) => ms(b.created_at) - ms(a.created_at))
}

export async function fetchRun(id: string): Promise<PortfolioResult> {
  if (USE_FIXTURES) {
    const r = fixtureRunById(id)
    if (!r) throw new Error(`no fixture run ${id}`)
    return normalise(r)
  }
  return normalise(await json<PortfolioResult>(await fetch(`/api/portfolio/runs/${encodeURIComponent(id)}`)))
}
