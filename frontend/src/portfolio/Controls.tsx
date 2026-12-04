'use client'

/**
 * Run controls and the list of past runs.
 *
 * Form fields are kept as the strings the user typed and parsed only on Run, so a
 * half-typed "0." is not snapped back to 0 under the cursor. Strategy params are
 * stored as overrides on top of each `ParamSpec.default`: switching strategy clears
 * them, and the form can be drawn from the registry without an effect that copies
 * defaults into state.
 */
import { useMemo, useState } from 'react'

import type { PortfolioRunRequest } from '@/bindings/PortfolioRunRequest'
import type { PortfolioRunSummary } from '@/bindings/PortfolioRunSummary'
import type { StrategySpec } from '@/bindings/StrategySpec'
import type { UniverseSymbol } from '@/bindings/UniverseSymbol'
import { pct, signedPct } from '@/format'
import { ms } from './api'

type Props = {
  strategies: StrategySpec[]
  universe: UniverseSymbol[]
  runs: PortfolioRunSummary[]
  currentRunId: string | null
  running: boolean
  onRun: (req: PortfolioRunRequest) => void
  onLoadRun: (id: string) => void
}

type Form = {
  /** `null` until the box is edited: the pool is then the whole universe (see `listed`). */
  symbols: string | null
  /** Empty means "Jan 1 of this year", resolved when Run is pressed (see `yearStartIso`). */
  start: string
  /** Empty means "today", resolved when Run is pressed (see `todayIso`). */
  end: string
  cash: string
  fee: string
  slip: string
  gross: string
  /** Percent of equity, as typed: "0.5" means 0.005. */
  minTrade: string
  short: boolean
  benchmark: string
  /** Percent, as typed: "10" means 0.10. */
  target: string
  /** Fills per calendar week; empty means no cap. */
  maxWeek: string
}

const DEFAULT_FORM: Form = {
  symbols: null,
  start: '',
  end: '',
  cash: '100000',
  fee: '5',
  slip: '5',
  gross: '1.0',
  minTrade: '0.5',
  short: false,
  benchmark: 'SPY',
  target: '10',
  maxWeek: '10',
}

/** Unlisted symbols (no row in `universe.csv`) have an empty sector. */
const NO_SECTOR = '(unlisted)'

/** Comma, space or newline separated; uppercased; first occurrence wins. */
function parseSymbols(text: string): string[] {
  return [...new Set(text.split(/[\s,;]+/).map((s) => s.trim().toUpperCase()).filter(Boolean))]
}

/**
 * Today's date is read when Run is pressed, not during render. The page is
 * pre-rendered at build time (static export), so a date computed in render would be
 * the build date in the HTML and a different one after hydration.
 */
function todayIso(): string {
  const d = new Date()
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`
}

/** Same reasoning as `todayIso`: resolved on Run, never during render. */
function yearStartIso(): string {
  return `${new Date().getFullYear()}-01-01`
}

export function Controls({ strategies, universe, runs, currentRunId, running, onRun, onLoadRun }: Props) {
  const [form, setForm] = useState<Form>(DEFAULT_FORM)
  const [chosen, setChosen] = useState('')
  const [overrides, setOverrides] = useState<Record<string, string>>({})
  const [sector, setSector] = useState('')
  const [invalid, setInvalid] = useState<string | null>(null)

  // Derived, not stored: the first strategy is selected until the user picks one.
  const spec = strategies.find((s) => s.id === chosen) ?? strategies[0] ?? null

  // The box is a POOL the strategy chooses from, not a list of things to buy. Its
  // default is the owner's universe: the names `universe.csv` lists that have stored
  // bars. Bar files outside that list (a crypto pair, an ETF someone backfilled) are
  // left out: they are not part of the pool, and a crypto pair's 7-day calendar would
  // change what "every 5 sessions" means for the stocks.
  const listed = useMemo(() => universe.filter((u) => u.name !== '').map((u) => u.symbol), [universe])
  const poolText = form.symbols ?? listed.join(', ')
  const symbols = parseSymbols(poolText)

  const sectors = useMemo(() => {
    const out = new Map<string, number>()
    for (const u of universe) {
      const k = u.sector || NO_SECTOR
      out.set(k, (out.get(k) ?? 0) + 1)
    }
    // Alphabetical, with the unlisted bucket last so a real sector is preselected.
    return [...out.entries()].sort((a, b) => Number(a[0] === NO_SECTOR) - Number(b[0] === NO_SECTOR) || a[0].localeCompare(b[0]))
  }, [universe])
  const pickedSector = sector || sectors[0]?.[0] || ''

  const set = <K extends keyof Form>(k: K, v: Form[K]) => setForm((f) => ({ ...f, [k]: v }))
  const addSymbols = (more: string[]) => set('symbols', parseSymbols(`${poolText}\n${more.join(' ')}`).join(', '))

  // One line saying what the chosen strategy does with the pool. A strategy with a
  // `top_n` knob picks that many; `equal_weight` is the control that buys every name,
  // which with a large pool puts each position under the minimum order size, so
  // nothing fills and the result is a flat line. Said here, before the run.
  const topNSpec = spec?.params.find((p) => p.key === 'top_n')
  const topN = topNSpec ? Number(overrides.top_n ?? topNSpec.default) : null
  const perName = symbols.length > 0 ? 100 / symbols.length : 0
  const minTradePct = Number(form.minTrade)
  let poolNote = ''
  let poolWarn = false
  if (spec && topN != null) {
    poolNote = `选股池不是买入清单：当前策略每次只从这 ${symbols.length} 只里挑，最多同时持有 ${topN} 只。`
  } else if (spec?.id === 'equal_weight') {
    poolNote = `注意：Equal weight 是对照组，它不挑股票，会把池子里的 ${symbols.length} 只全部买入，每只约 ${perName.toFixed(2)}%。`
    if (Number.isFinite(minTradePct) && perName < minTradePct) {
      poolNote += `每只的仓位小于最小下单比例 ${minTradePct}%，所以一笔都不会成交。`
    }
    poolWarn = symbols.length > 20
  } else if (spec) {
    poolNote = '选股池不是买入清单，但当前策略持有的只数不固定，可能很多，见下方的策略说明。'
  }

  function submit() {
    const num = (label: string, s: string) => {
      const x = Number(s)
      if (s.trim() === '' || !Number.isFinite(x)) throw new Error(`${label} is not a number`)
      return x
    }
    try {
      if (!spec) throw new Error('no strategy loaded')
      if (symbols.length === 0) throw new Error('add at least one symbol')
      const params: Record<string, number> = {}
      for (const p of spec.params) {
        const v = overrides[p.key] != null ? num(p.label, overrides[p.key]) : p.default
        if (v < p.min || v > p.max) throw new Error(`${p.label} must be between ${p.min} and ${p.max}`)
        params[p.key] = v
      }
      let maxWeek: number | undefined
      if (form.maxWeek.trim() !== '') {
        maxWeek = num('Max trades / week', form.maxWeek)
        if (!Number.isInteger(maxWeek) || maxWeek < 1) throw new Error('Max trades / week must be a whole number ≥ 1, or empty for no cap')
      }
      const req: PortfolioRunRequest = {
        symbols,
        strategy: spec.id,
        params,
        days: null,
        start: form.start || yearStartIso(),
        end: form.end || todayIso(),
        starting_cash: num('Starting cash', form.cash),
        fee_bps: num('Fee', form.fee),
        slippage_bps: num('Slippage', form.slip),
        max_gross: num('Max gross', form.gross),
        allow_short: form.short,
        min_trade_pct: num('Min trade', form.minTrade) / 100,
        benchmark: form.benchmark.trim().toUpperCase() || null,
        monthly_target: num('Monthly target', form.target) / 100,
        // Optional in the binding: left out (undefined, dropped by JSON) = no cap.
        max_trades_per_week: maxWeek,
      }
      setInvalid(null)
      onRun(req)
    } catch (e) {
      setInvalid(e instanceof Error ? e.message : String(e))
    }
  }

  return (
    <div className="panel">
      <div className="panel-row pf-top">
        <span className="panel-label" title="选股池：策略只在这些票里挑">
          Pool
        </span>
        <div className="pf-symbols">
          <textarea
            className="pf-textarea"
            rows={3}
            value={poolText}
            onChange={(e) => set('symbols', e.target.value)}
            placeholder="NVDA, MSFT, JPM … (comma, space or newline)"
            aria-label="Pool of symbols the strategy chooses from"
          />
          {poolNote && <div className={poolWarn ? 'pf-pool-note warn' : 'pf-pool-note'}>{poolNote}</div>}
          <div className="row pf-universe">
            <span className="dim">
              {symbols.length} in the pool · your universe has {listed.length}
            </span>
            {sectors.length > 0 && (
              <>
                <select className="pf-select" value={pickedSector} onChange={(e) => setSector(e.target.value)} aria-label="Sector">
                  {sectors.map(([name, n]) => (
                    <option key={name} value={name}>
                      {name} ({n})
                    </option>
                  ))}
                </select>
                <button
                  type="button"
                  className="seg-btn"
                  onClick={() => addSymbols(universe.filter((u) => (u.sector || NO_SECTOR) === pickedSector).map((u) => u.symbol))}
                >
                  Add sector
                </button>
                <button
                  type="button"
                  className="seg-btn"
                  title="Reset the pool to every name in config/universe.csv that has stored bars"
                  onClick={() => set('symbols', listed.join(', '))}
                >
                  Whole universe
                </button>
              </>
            )}
            <button type="button" className="seg-btn" onClick={() => set('symbols', '')} disabled={symbols.length === 0}>
              Clear
            </button>
          </div>
        </div>
      </div>

      <div className="panel-row">
        <span className="panel-label">Strategy</span>
        <select
          className="pf-select"
          value={spec?.id ?? ''}
          onChange={(e) => {
            setChosen(e.target.value)
            setOverrides({})
          }}
          aria-label="Strategy"
        >
          {strategies.map((s) => (
            <option key={s.id} value={s.id}>
              {s.name}
            </option>
          ))}
        </select>
        {spec?.params.map((p) => (
          <label key={p.key} className="numfield" title={p.help}>
            {p.label}
            <input
              type="number"
              min={p.min}
              max={p.max}
              step={p.integer ? 1 : 'any'}
              value={overrides[p.key] ?? String(p.default)}
              onChange={(e) => setOverrides((o) => ({ ...o, [p.key]: e.target.value }))}
            />
          </label>
        ))}
        {spec && <span className="hint pf-desc">{spec.description}</span>}
      </div>

      <div className="panel-row">
        <span className="panel-label">Window</span>
        <input type="date" value={form.start} onChange={(e) => set('start', e.target.value)} aria-label="Start" />
        <span className="dim">to</span>
        <input type="date" value={form.end} onChange={(e) => set('end', e.target.value)} aria-label="End" />
        <span className="dim">
          {[form.start ? '' : 'empty start = Jan 1 this year', form.end ? '' : 'empty end = today'].filter(Boolean).join(' · ')}
        </span>
      </div>

      <div className="panel-row">
        <span className="panel-label">Book</span>
        <label className="numfield">
          Starting cash $
          <input type="number" min={0} step={1000} value={form.cash} onChange={(e) => set('cash', e.target.value)} />
        </label>
        <label className="numfield" title="Commission per side, basis points of notional">
          Fee bps
          <input type="number" min={0} step={1} value={form.fee} onChange={(e) => set('fee', e.target.value)} />
        </label>
        <label className="numfield" title="Fill offset against you, basis points of the open">
          Slippage bps
          <input type="number" min={0} step={1} value={form.slip} onChange={(e) => set('slip', e.target.value)} />
        </label>
        <label className="numfield" title="Cap on the sum of |weight|: 1.0 = fully invested, 2.0 = 200% gross">
          Max gross
          <input type="number" min={0} step={0.1} value={form.gross} onChange={(e) => set('gross', e.target.value)} />
        </label>
        <label className="numfield" title="Orders smaller than this % of equity are skipped">
          Min trade %
          <input type="number" min={0} step={0.1} value={form.minTrade} onChange={(e) => set('minTrade', e.target.value)} />
        </label>
        <label className="numfield" title="When off, negative weights are clamped to 0">
          <input type="checkbox" checked={form.short} onChange={(e) => set('short', e.target.checked)} />
          Allow shorts
        </label>
        <label
          className="numfield"
          title="One trade = one fill of one symbol. Counted per calendar week (Mon-Sun). Orders over the cap are dropped by the engine."
        >
          Max trades / week
          <input
            type="number"
            min={1}
            step={1}
            value={form.maxWeek}
            onChange={(e) => set('maxWeek', e.target.value)}
            placeholder="no cap"
          />
        </label>
      </div>

      <div className="panel-row">
        <span className="panel-label">Compare</span>
        <label className="numfield" title="Buy-and-hold line drawn beside equity; empty for none">
          Benchmark
          <input className="pf-bench" type="text" value={form.benchmark} onChange={(e) => set('benchmark', e.target.value)} />
        </label>
        <label className="numfield" title="Display only: the metrics count the months that reach it">
          Monthly target %
          <input type="number" step={1} value={form.target} onChange={(e) => set('target', e.target.value)} />
        </label>
        <button type="button" className="run" disabled={running || !spec} onClick={submit}>
          {running ? 'Running…' : 'Run'}
        </button>
      </div>

      {invalid && <div className="error">{invalid}</div>}

      {runs.length > 0 && (
        <details className="pf-runs">
          <summary>Past runs ({runs.length})</summary>
          <div className="scroll pf-runs-list">
            <table>
              <thead>
                <tr>
                  <th>Created</th>
                  <th>Strategy</th>
                  <th>Window</th>
                  <th className="num">Names</th>
                  <th className="num">Return</th>
                  <th className="num">Max DD</th>
                </tr>
              </thead>
              <tbody>
                {runs.map((r) => (
                  <tr key={r.run_id} className={r.run_id === currentRunId ? 'sel' : ''} onClick={() => onLoadRun(r.run_id)}>
                    <td>{new Date(ms(r.created_at)).toLocaleString()}</td>
                    <td>{r.config.strategy}</td>
                    <td>
                      {r.config.window_start} → {r.config.window_end}
                    </td>
                    <td className="num">{r.config.symbols.length}</td>
                    <td className={`num ${r.total_return >= 0 ? 'pos' : 'neg'}`}>{signedPct(r.total_return)}</td>
                    <td className="num">{pct(r.max_drawdown)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </details>
      )}
    </div>
  )
}
