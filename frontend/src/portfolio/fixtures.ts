/**
 * Synthetic portfolio runs, so the page can be built and demoed with no backend:
 *
 *     NEXT_PUBLIC_USE_FIXTURES=true npm run dev
 *
 * Shapes, not prices. Every series is a seeded random walk indexed to 100, so the
 * same controls always redraw the same chart and nothing here looks like a quote.
 * The book-keeping is structurally the engine's, though: decide at the close, fill
 * at the next open ± slippage, fees on every fill, FIFO lots per symbol (longs and
 * shorts), orders decided on the last day never fill. So the UI has to cope with
 * the same things the real run produces: rebalances that touch several names at
 * once, partial lot closes, flips from long to short, open lots at the end.
 *
 * The two "strategies" below are fixtures too; the real registry lives in Rust and
 * comes from `GET /api/portfolio/strategies`.
 */
import type { FillRecord } from '@/bindings/FillRecord'
import type { MonthlyReturn } from '@/bindings/MonthlyReturn'
import type { PortfolioDay } from '@/bindings/PortfolioDay'
import type { PortfolioMetrics } from '@/bindings/PortfolioMetrics'
import type { PortfolioResult } from '@/bindings/PortfolioResult'
import type { PortfolioRunRequest } from '@/bindings/PortfolioRunRequest'
import type { PortfolioRunSummary } from '@/bindings/PortfolioRunSummary'
import type { PositionSnap } from '@/bindings/PositionSnap'
import type { StrategySpec } from '@/bindings/StrategySpec'
import type { Trade } from '@/bindings/Trade'
import type { UniverseSymbol } from '@/bindings/UniverseSymbol'

const MS_PER_DAY = 86_400_000

/**
 * The bindings type timestamps as `bigint` (Rust `i64`), but the real wire carries
 * JSON numbers. Fixtures put numbers there too, so the page sees the same runtime
 * values in both modes; the cast only satisfies the generated type.
 */
type Millis = PortfolioDay['ts']
const wire = (t: number) => t as unknown as Millis

/** `Trade` is about to gain `side` in Rust; until the binding has it, add it here. */
type SidedTrade = Trade & { side?: string }

const iso = (t: number) => new Date(t).toISOString().slice(0, 10)

// ─────────────────────────────────────────────────────────── deterministic rng

function hashString(s: string): number {
  let h = 2166136261
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i)
    h = Math.imul(h, 16777619)
  }
  return h >>> 0
}

/** mulberry32: small, fast, identical across reloads. */
function rng(seed: number): () => number {
  let a = seed >>> 0
  return () => {
    a = (a + 0x6d2b79f5) >>> 0
    let t = Math.imul(a ^ (a >>> 15), 1 | a)
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
  }
}

function gauss(next: () => number): number {
  const u = Math.max(next(), 1e-9)
  return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * next())
}

// ─────────────────────────────────────────────────────── registry + universe

export function fixtureStrategies(): StrategySpec[] {
  return [
    {
      id: 'momentum_rotation',
      name: 'Momentum rotation (fixture)',
      description:
        'Every N sessions, hold the top K names by trailing return at equal weight; with shorts on, short the weakest name.',
      steps: ['Rank the names by trailing return every N sessions.', 'Hold the top K at equal weight; short the weakest when shorts are on.'],
      reason_help: 'reason reads like "trailing +12.3%, rank 1/4".',
      params: [
        { key: 'lookback', label: 'Lookback', default: 63, min: 5, max: 252, integer: true, help: 'Sessions of trailing return used to rank the names.' },
        { key: 'top_k', label: 'Top K', default: 3, min: 1, max: 20, integer: true, help: 'How many names to hold long.' },
        { key: 'rebalance_every', label: 'Rebalance every', default: 21, min: 1, max: 126, integer: true, help: 'Sessions between rebalances.' },
      ],
    },
    {
      id: 'equal_weight',
      name: 'Equal weight (fixture)',
      description: 'Hold every symbol at the same weight and rebalance back to it every N sessions.',
      steps: ['Every N sessions, give every symbol the same weight.', 'Let the weights drift in between.'],
      reason_help: 'reason reads like "equal weight, 1/4".',
      params: [
        { key: 'rebalance_every', label: 'Rebalance every', default: 21, min: 1, max: 126, integer: true, help: 'Sessions between rebalances.' },
      ],
    },
  ]
}

export function fixtureUniverse(): UniverseSymbol[] {
  const rows: [string, string, string][] = [
    ['NVDA', 'NVIDIA', 'Semiconductors'],
    ['AMD', 'Advanced Micro Devices', 'Semiconductors'],
    ['MU', 'Micron Technology', 'Semiconductors'],
    ['AVGO', 'Broadcom', 'Semiconductors'],
    ['MSFT', 'Microsoft', 'Software'],
    ['ORCL', 'Oracle', 'Software'],
    ['AAPL', 'Apple', 'Hardware'],
    ['JPM', 'JPMorgan Chase', 'Financials'],
    ['GS', 'Goldman Sachs', 'Financials'],
    ['XOM', 'Exxon Mobil', 'Energy'],
    ['CVX', 'Chevron', 'Energy'],
    ['SPY', 'SPDR S&P 500 ETF', 'ETF'],
    ['QQQ', 'Invesco QQQ', 'ETF'],
    ['ZZZT', '', ''],
  ]
  const today = iso(Math.floor(Date.now() / MS_PER_DAY) * MS_PER_DAY)
  return rows.map(([symbol, name, sector]) => ({ symbol, name, sector, first_day: '2019-01-02', last_day: today }))
}

// ────────────────────────────────────────────────────────────── the run

/** Weekdays only; holidays are ignored in fixtures. */
function sessions(startMs: number, endMs: number): number[] {
  const out: number[] = []
  for (let t = startMs; t <= endMs; t += MS_PER_DAY) {
    const dow = new Date(t).getUTCDay()
    if (dow !== 0 && dow !== 6) out.push(t)
  }
  return out
}

/** Opens and closes for `n` sessions, seeded by symbol and window. */
function series(symbol: string, n: number, seedKey: string): { open: number[]; close: number[] } {
  const next = rng(hashString(`${symbol}|${seedKey}`))
  const drift = ((hashString(`${symbol}:drift`) % 100) / 100 - 0.4) * 0.0016
  const vol = symbol === 'SPY' || symbol === 'QQQ' ? 0.01 : 0.019
  const open: number[] = []
  const close: number[] = []
  let p = 100
  for (let i = 0; i < n; i++) {
    const o = p * Math.exp(0.003 * gauss(next)) // overnight gap
    const c = o * Math.exp(drift + vol * gauss(next))
    open.push(o)
    close.push(c)
    p = c
  }
  return { open, close }
}

type Lot = { ts: number; price: number; qty: number; fee: number; reason: string }
type Order = { symbol: string; qty: number; decided: number; reason: string }

const runs: PortfolioResult[] = []

export function fixtureRun(req: PortfolioRunRequest): PortfolioResult {
  const symbols = [...new Set(req.symbols.map((s) => s.trim().toUpperCase()).filter(Boolean))]
  if (symbols.length === 0) throw new Error('no symbols')
  const spec = fixtureStrategies().find((s) => s.id === req.strategy)
  if (!spec) throw new Error(`unknown strategy ${req.strategy}`)
  const params: Record<string, number> = {}
  for (const p of spec.params) params[p.key] = req.params[p.key] ?? p.default

  const today = Math.floor(Date.now() / MS_PER_DAY) * MS_PER_DAY
  const parse = (d: string) => Date.parse(`${d}T00:00:00Z`)
  const endMs = req.end ? parse(req.end) : today
  const startMs = req.days != null ? endMs - Math.ceil(req.days * 1.45) * MS_PER_DAY : req.start ? parse(req.start) : endMs - 365 * MS_PER_DAY
  const days = sessions(Math.min(startMs, endMs), Math.max(startMs, endMs)).slice(-2000)
  if (days.length < 2) throw new Error('the window has fewer than two sessions')

  const lookback = params.lookback ?? 0
  const topK = Math.max(1, Math.round(params.top_k ?? symbols.length))
  const every = Math.max(1, Math.round(params.rebalance_every ?? 21))
  const warm = lookback + 1
  const seedKey = `${iso(days[0])}|${iso(days[days.length - 1])}`
  const px = new Map(symbols.map((s) => [s, series(s, warm + days.length, seedKey)]))

  const feeRate = req.fee_bps / 10_000
  const slip = req.slippage_bps / 10_000
  let cash = req.starting_cash
  const book = new Map<string, Lot[]>(symbols.map((s) => [s, []]))
  const held = (s: string) => (book.get(s) ?? []).reduce((a, l) => a + l.qty, 0)
  const trades: SidedTrade[] = []
  let pending: Order[] = []
  let targets = new Map<string, number>()
  let turnover = 0
  let fees = 0

  /** Apply a signed fill: close opposite lots FIFO, then open a lot with the rest. */
  function fill(symbol: string, dq: number, price: number, fee: number, ts: number, reason: string) {
    const lots = book.get(symbol) ?? []
    const feePerUnit = fee / Math.abs(dq)
    let rest = dq
    while (Math.abs(rest) > 1e-9 && lots.length > 0 && Math.sign(lots[0].qty) !== Math.sign(rest)) {
      const lot = lots[0]
      const dir = Math.sign(lot.qty)
      const q = Math.min(Math.abs(rest), Math.abs(lot.qty))
      const entryFee = (lot.fee * q) / Math.abs(lot.qty)
      const exitFee = feePerUnit * q
      const pnl = dir * (price - lot.price) * q - entryFee - exitFee
      trades.push({
        symbol, side: dir > 0 ? 'long' : 'short',
        entry_ts: wire(lot.ts), entry_price: lot.price, exit_ts: wire(ts), exit_price: price, qty: q,
        pnl, pnl_pct: pnl / (lot.price * q), fees: entryFee + exitFee,
        entry_reason: lot.reason, exit_reason: reason,
      })
      lot.qty -= dir * q
      lot.fee -= entryFee
      rest += dir * q
      if (Math.abs(lot.qty) < 1e-9) lots.shift()
    }
    if (Math.abs(rest) > 1e-9) lots.push({ ts, price, qty: rest, fee: feePerUnit * Math.abs(rest), reason })
    cash -= dq * price + fee
  }

  const out: PortfolioDay[] = []
  for (let i = 0; i < days.length; i++) {
    const j = warm + i
    const ts = days[i]

    // 1. Yesterday's orders fill at today's open, sells first so cash is there for buys.
    const fills: FillRecord[] = []
    for (const o of [...pending].sort((a, b) => a.qty - b.qty)) {
      const open = px.get(o.symbol)?.open[j] ?? 0
      const price = open * (1 + Math.sign(o.qty) * slip)
      const notional = Math.abs(o.qty) * price
      const fee = notional * feeRate
      fill(o.symbol, o.qty, price, fee, ts, o.reason)
      turnover += notional
      fees += fee
      fills.push({
        symbol: o.symbol, side: o.qty > 0 ? 'Buy' : 'Sell', qty: Math.abs(o.qty), price, fee, notional,
        decided_ts: wire(o.decided), reason: o.reason,
      })
    }
    pending = []

    // 2. Mark to the close.
    const close = (s: string) => px.get(s)?.close[j] ?? 0
    const marks = symbols.map((s) => ({ s, q: held(s), c: close(s) }))
    const equity = cash + marks.reduce((a, m) => a + m.q * m.c, 0)
    const positions: PositionSnap[] = marks
      .filter((m) => Math.abs(m.q) > 1e-9)
      .map(({ s, q, c }) => {
        const lots = book.get(s) ?? []
        const absQ = lots.reduce((a, l) => a + Math.abs(l.qty), 0)
        const avg = lots.reduce((a, l) => a + Math.abs(l.qty) * l.price, 0) / absQ
        return { symbol: s, qty: q, price: c, value: q * c, weight: (q * c) / equity, avg_cost: avg, unrealized_pnl: (c - avg) * q }
      })

    // 3. Decide at the close; the orders fill tomorrow (never, on the last day).
    const notes: string[] = []
    if (i % every === 0) {
      const ret = (s: string) => (lookback > 0 ? close(s) / (px.get(s)?.close[j - lookback] ?? close(s)) - 1 : 0)
      const next = new Map<string, number>()
      if (spec.id === 'equal_weight') {
        for (const s of symbols) next.set(s, req.max_gross / symbols.length)
      } else {
        const ranked = [...symbols].sort((a, b) => ret(b) - ret(a))
        const k = Math.min(topK, ranked.length)
        const shortOne = req.allow_short && ranked.length > k
        const longW = (shortOne ? 0.75 : 1) * req.max_gross / k
        ranked.slice(0, k).forEach((s) => next.set(s, longW))
        if (shortOne) next.set(ranked[ranked.length - 1], -0.25 * req.max_gross)
      }
      for (const s of symbols) {
        const was = targets.get(s) ?? 0
        const w = next.get(s) ?? 0
        const why = lookback > 0 ? `${lookback}d return ${(ret(s) * 100).toFixed(1)}%` : 'equal weight'
        const reason = `target ${(w * 100).toFixed(1)}% (${why})`
        if (Math.abs(w - was) > 1e-9) notes.push(`${s}: target ${(was * 100).toFixed(1)}% → ${(w * 100).toFixed(1)}% · ${why}`)
        const want = Math.trunc((w * equity) / close(s))
        const dq = want - held(s)
        if (dq !== 0 && Math.abs(dq * close(s)) >= req.min_trade_pct * equity) {
          pending.push({ symbol: s, qty: dq, decided: ts, reason })
        }
      }
      targets = next
    }

    const gross = positions.reduce((a, p) => a + Math.abs(p.value), 0)
    const net = positions.reduce((a, p) => a + p.value, 0)
    out.push({
      ts: wire(ts), equity, cash, gross_exposure: gross / equity, net_exposure: net / equity,
      positions, fills, notes, benchmark_equity: null,
    })
  }

  // Benchmark: buy and hold, scaled to the starting cash on the first day.
  const bench = req.benchmark?.trim().toUpperCase() || null
  if (bench) {
    const b = series(bench, warm + days.length, seedKey).close
    out.forEach((d, i) => (d.benchmark_equity = (req.starting_cash * b[warm + i]) / b[warm]))
  }

  // Lots still open at the end are reported with a null exit, marked at the last close.
  const lastJ = warm + days.length - 1
  for (const s of symbols) {
    for (const lot of book.get(s) ?? []) {
      const dir = Math.sign(lot.qty)
      const q = Math.abs(lot.qty)
      const mark = px.get(s)?.close[lastJ] ?? lot.price
      const pnl = dir * (mark - lot.price) * q - lot.fee
      trades.push({
        symbol: s, side: dir > 0 ? 'long' : 'short',
        entry_ts: wire(lot.ts), entry_price: lot.price, exit_ts: null, exit_price: null, qty: q,
        pnl, pnl_pct: pnl / (lot.price * q), fees: lot.fee, entry_reason: lot.reason, exit_reason: '',
      })
    }
  }

  const created = Date.now()
  const result: PortfolioResult = {
    run_id: `fixture_${created.toString(36)}`,
    created_at: wire(created),
    config: {
      strategy: spec.id, params, symbols, skipped_symbols: [],
      starting_cash: req.starting_cash, fee_bps: req.fee_bps, slippage_bps: req.slippage_bps,
      max_gross: req.max_gross, allow_short: req.allow_short, min_trade_pct: req.min_trade_pct,
      benchmark: bench, monthly_target: req.monthly_target,
      max_trades_per_week: req.max_trades_per_week ?? null,
      window_start: iso(days[0]), window_end: iso(days[days.length - 1]), git_sha: 'fixture',
    },
    days: out,
    trades,
    metrics: metrics(out, trades, req.starting_cash, fees, turnover, req.monthly_target),
  }
  runs.unshift(result)
  runs.splice(20)
  return result
}

function metrics(
  days: PortfolioDay[], trades: Trade[], start: number, fees: number, turnover: number, target: number,
): PortfolioMetrics {
  const eq = days.map((d) => d.equity)
  const final = eq[eq.length - 1]
  let peak = start
  let mdd = 0
  for (const e of eq) {
    peak = Math.max(peak, e)
    mdd = Math.max(mdd, (peak - e) / peak)
  }
  const rets = eq.slice(1).map((e, i) => e / eq[i] - 1)
  const mean = rets.reduce((a, b) => a + b, 0) / Math.max(1, rets.length)
  const sd = Math.sqrt(rets.reduce((a, r) => a + (r - mean) ** 2, 0) / Math.max(1, rets.length - 1))
  const closed = trades.filter((t) => t.exit_ts != null)
  const wins = closed.filter((t) => t.pnl > 0)
  const won = wins.reduce((a, t) => a + t.pnl, 0)
  const lost = -closed.filter((t) => t.pnl <= 0).reduce((a, t) => a + t.pnl, 0)
  const monthly = monthlyReturns(days, start)
  const benchLast = days[days.length - 1].benchmark_equity
  // Fills per Monday-start (ISO) week: epoch day 0 is a Thursday, so +3 lands weeks on Monday.
  const perWeek = new Map<number, number>()
  for (const d of days) {
    const week = Math.floor((Math.floor(Number(d.ts) / 86_400_000) + 3) / 7)
    perWeek.set(week, (perWeek.get(week) ?? 0) + d.fills.length)
  }
  return {
    total_return: final / start - 1,
    cagr: (final / start) ** (252 / days.length) - 1,
    max_drawdown: mdd,
    sharpe: sd > 0 ? (mean / sd) * Math.sqrt(252) : 0,
    num_trades: closed.length,
    win_rate: closed.length ? wins.length / closed.length : 0,
    profit_factor: lost > 0 ? won / lost : won > 0 ? null : 0,
    total_fees: fees,
    turnover: turnover / (eq.reduce((a, b) => a + b, 0) / eq.length),
    avg_gross_exposure: days.reduce((a, d) => a + d.gross_exposure, 0) / days.length,
    benchmark_return: benchLast != null ? benchLast / start - 1 : null,
    monthly,
    best_month: Math.max(...monthly.map((m) => m.ret)),
    worst_month: Math.min(...monthly.map((m) => m.ret)),
    months_hitting_target: monthly.filter((m) => m.ret >= target).length,
    max_trades_in_week: Math.max(0, ...perWeek.values()),
    fills: days.reduce((a, d) => a + d.fills.length, 0),
  }
}

/** From the previous month's last equity (or the starting cash) to this month's last. */
function monthlyReturns(days: PortfolioDay[], start: number): MonthlyReturn[] {
  const last = new Map<string, PortfolioDay>()
  for (const d of days) last.set(iso(Number(d.ts)).slice(0, 7), d)
  let prevEq = start
  let prevBench = start
  return [...last.entries()].map(([month, d]) => {
    const ret = d.equity / prevEq - 1
    const benchmark_ret = d.benchmark_equity != null ? d.benchmark_equity / prevBench - 1 : null
    prevEq = d.equity
    if (d.benchmark_equity != null) prevBench = d.benchmark_equity
    return { month, ret, benchmark_ret }
  })
}

/** Runs made in this browser tab, newest first, so "Past runs" works in fixture mode. */
export function fixtureRuns(): PortfolioRunSummary[] {
  return runs.map((r) => ({
    run_id: r.run_id, created_at: r.created_at, config: r.config,
    total_return: r.metrics.total_return, max_drawdown: r.metrics.max_drawdown,
  }))
}

export function fixtureRunById(id: string): PortfolioResult | null {
  return runs.find((r) => r.run_id === id) ?? null
}
