'use client'

/**
 * The portfolio replay page (#117): one book of cash across many symbols, run day
 * by day, then walked through one session at a time.
 *
 * State lives here and flows down. The one shared piece is `cursor`, the index of
 * the day on screen: the chart (hover / click), the scrubber, and the trade log all
 * move it, and the day panel and trade log read it.
 *
 * Hover follows the mouse until something pins the cursor. Clicking the chart pins
 * or unpins; using the scrubber or clicking a trade pins too, because otherwise the
 * next mouse move over the chart would throw the chosen day away. While playing,
 * hover is ignored for the same reason.
 */
import { useCallback, useEffect, useState } from 'react'
import dynamic from 'next/dynamic'

import type { PortfolioResult } from '@/bindings/PortfolioResult'
import type { PortfolioRunRequest } from '@/bindings/PortfolioRunRequest'
import type { PortfolioRunSummary } from '@/bindings/PortfolioRunSummary'
import type { StrategySpec } from '@/bindings/StrategySpec'
import type { UniverseSymbol } from '@/bindings/UniverseSymbol'
import { date, pct } from '@/format'
import { fetchRun, fetchStrategies, fetchUniverse, listRuns, ms, runPortfolio, usingFixtures } from './api'
import { Controls } from './Controls'
import { DayPanel } from './DayPanel'
import { HowItDecides } from './HowItDecides'
import { MetricCards } from './MetricCards'
import { MonthlyGrid } from './MonthlyGrid'
import { Scrubber } from './Scrubber'
import { TradeLog } from './TradeLog'

// Canvas chart: client only, kept out of the static pre-render (see `App.tsx`).
const EquityChart = dynamic(() => import('./EquityChart').then((m) => m.EquityChart), { ssr: false })

/** Fixture mode only: a first run so the demo page is never empty. */
const DEMO_REQUEST: Omit<PortfolioRunRequest, 'strategy'> = {
  symbols: ['NVDA', 'MSFT', 'JPM', 'XOM'],
  params: {},
  days: null,
  start: '2024-01-01',
  end: null,
  starting_cash: 100_000,
  fee_bps: 5,
  slippage_bps: 5,
  max_gross: 1,
  allow_short: false,
  min_trade_pct: 0.005,
  benchmark: 'SPY',
  monthly_target: 0.1,
  max_trades_per_week: 10,
}

function Section({ n, title, sub }: { n: number; title: string; sub: string }) {
  return (
    <div className="sec">
      <span className="sec-n">{n}</span>
      <h2>{title}</h2>
      <span className="dim">{sub}</span>
    </div>
  )
}

/** Index of the last day at or before `ts`, for jumping from a trade to the chart. */
function dayIndexAt(days: PortfolioResult['days'], ts: number): number {
  let best = 0
  for (let i = 0; i < days.length; i++) {
    if (ms(days[i].ts) <= ts) best = i
    else break
  }
  return best
}

export function PortfolioApp() {
  const [strategies, setStrategies] = useState<StrategySpec[]>([])
  const [universe, setUniverse] = useState<UniverseSymbol[]>([])
  const [runs, setRuns] = useState<PortfolioRunSummary[]>([])
  const [result, setResult] = useState<PortfolioResult | null>(null)
  const [cursor, setCursor] = useState(0)
  const [pinned, setPinned] = useState(false)
  const [playing, setPlaying] = useState(false)
  const [running, setRunning] = useState(false)
  const [error, setError] = useState<string | null>(null)

  /** Show a run, cursor on its last day: the whole curve and the final book. */
  const show = useCallback((r: PortfolioResult) => {
    setResult(r)
    setCursor(Math.max(0, r.days.length - 1))
    setPinned(false)
    setPlaying(false)
  }, [])

  const run = useCallback(
    async (req: PortfolioRunRequest) => {
      setRunning(true)
      setError(null)
      try {
        show(await runPortfolio(req))
        setRuns(await listRuns())
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e))
      } finally {
        setRunning(false)
      }
    },
    [show],
  )

  const load = useCallback(
    async (id: string) => {
      setError(null)
      try {
        show(await fetchRun(id))
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e))
      }
    },
    [show],
  )

  // Lists for the controls, then something to look at: the newest stored run (a
  // read, no new file), or in fixture mode a demo run.
  useEffect(() => {
    fetchUniverse().then(setUniverse).catch(() => setUniverse([]))
    fetchStrategies()
      .then((specs) => {
        setStrategies(specs)
        if (usingFixtures && specs[0]) void run({ ...DEMO_REQUEST, strategy: specs[0].id })
      })
      .catch((e) => setError(`strategies: ${e instanceof Error ? e.message : String(e)}`))
    if (!usingFixtures) {
      listRuns()
        .then((rows) => {
          setRuns(rows)
          if (rows[0]) void load(rows[0].run_id)
        })
        .catch(() => setRuns([]))
    }
  }, [run, load])

  const days = result?.days ?? []
  const idx = Math.min(cursor, Math.max(0, days.length - 1))
  const day = days[idx] ?? null
  const cfg = result?.config ?? null

  const pinAt = (i: number) => {
    setPlaying(false)
    setPinned(true)
    setCursor(i)
  }

  return (
    <div className="pad">
      <header className="row head">
        <h1>Portfolio</h1>
        <span className="dim">one book, many names · replay it day by day</span>
        {usingFixtures && (
          <span className="badge" title="No backend is being called. Numbers here are synthetic.">
            synthetic data
          </span>
        )}
      </header>

      {usingFixtures && (
        <div className="error warn-box">
          <strong>These prices are invented, not market data.</strong> Every series is a seeded random
          walk indexed to 100, built in the browser; the strategies are fixtures too. This build was
          made with <code>NEXT_PUBLIC_USE_FIXTURES=true</code> for working on the page without a
          backend; a normal build calls <code>/api/portfolio/*</code>.
        </div>
      )}

      <Section n={1} title="Run" sub="选标的、策略和成本 · 跑一次或打开以前的结果" />
      <Controls
        strategies={strategies}
        universe={universe}
        runs={runs}
        currentRunId={result?.run_id ?? null}
        running={running}
        onRun={(req) => void run(req)}
        onLoadRun={(id) => void load(id)}
      />

      {error && <div className="error">Portfolio run failed: {error}</div>}

      {result && cfg && day && (
        <>
          <div className="row runline">
            <strong>{cfg.strategy}</strong>
            <span className="dim">
              {cfg.window_start} → {cfg.window_end}
            </span>
            <span className="dim">
              {cfg.symbols.length} names · {Object.entries(cfg.params).map(([k, v]) => `${k}=${v}`).join(' ')}
            </span>
            <span className="dim">
              {cfg.fee_bps} bps fee · {cfg.slippage_bps} bps slippage · max gross {cfg.max_gross} ·{' '}
              {cfg.allow_short ? 'shorts on' : 'long only'}
              {cfg.max_trades_per_week != null && ` · ≤ ${cfg.max_trades_per_week} trades/week`}
            </span>
            {cfg.skipped_symbols.length > 0 && (
              <span className="badge" title="Requested, but no bars in the window">
                skipped: {cfg.skipped_symbols.join(', ')}
              </span>
            )}
          </div>

          {days.every((d) => d.fills.length === 0) && (
            <div className="pf-pool-note warn">
              这次回测一笔成交都没有，所以净值是一条平线。最常见的原因是每个目标仓位都小于最小下单比例（这次是{' '}
              {(cfg.min_trade_pct * 100).toFixed(2)}%）：池子里有 {cfg.symbols.length - cfg.skipped_symbols.length}{' '}
              只票时，等权每只只有 {(100 / Math.max(1, cfg.symbols.length - cfg.skipped_symbols.length)).toFixed(2)}%。
              换一个只挑几只的策略，或者把 Min trade % 调低。
            </div>
          )}

          <HowItDecides spec={strategies.find((s) => s.id === cfg.strategy)} cfg={cfg} />

          <Section n={2} title="Result" sub="整体结果 · 扣完手续费和滑点" />
          <MetricCards
            metrics={result.metrics}
            target={cfg.monthly_target}
            benchmark={cfg.benchmark}
            maxTradesPerWeek={cfg.max_trades_per_week ?? null}
            sleeves={cfg.params.sleeves ?? 1}
          />
          <p className="hint pf-caveats">
            Caveats: fills at the next open ± slippage · universe = names listed today (survivorship
            bias) · shorts earn no rebate and pay no borrow · orders decided on the last day are not filled.
          </p>

          <Section n={3} title="Replay" sub="净值曲线 · 鼠标悬停看那一天,点一下钉住,拖动滑条一天天走" />
          <div className="pf-legend">
            <span><i className="pf-lg-line" /> 净值</span>
            <span><i className="pf-lg-bench" /> {cfg.benchmark ?? 'benchmark'} 买入持有，同样的本金</span>
            <span><i className="pf-lg-dot buy">3</i> 当天成交 3 笔，净买入</span>
            <span><i className="pf-lg-dot sell">2</i> 当天成交 2 笔，净卖出</span>
            <span><i className="pf-lg-cue" /> 回放游标：滑条停在的那一天</span>
            <span className="dim">
              {pinned ? '已钉住：点图表恢复跟随鼠标' : '悬停看当天，点图表钉住'}
            </span>
          </div>
          <EquityChart
            days={days}
            startingCash={cfg.starting_cash}
            benchmark={cfg.benchmark}
            cursor={idx}
            onHover={(i) => {
              if (!pinned && !playing) setCursor(i)
            }}
            onClick={(i) => {
              setPlaying(false)
              setPinned((p) => !p)
              setCursor(i)
            }}
            watermark={usingFixtures ? 'SIMULATED — NOT MARKET DATA' : undefined}
          />
          <Scrubber
            index={idx}
            count={days.length}
            label={date(ms(day.ts))}
            playing={playing}
            onIndex={(i) => {
              setPinned(true)
              setCursor(i)
            }}
            onPlaying={setPlaying}
          />

          <Section n={4} title="Day" sub="这一天 · 当天开盘成交了什么、收盘决定了什么、持仓" />
          <DayPanel day={day} prev={days[idx - 1] ?? null} startingCash={cfg.starting_cash} benchmark={cfg.benchmark} />

          <Section n={5} title="Trades" sub={`到这一天为止开过的仓 · 点一行跳到它平仓那天`} />
          <TradeLog
            trades={result.trades}
            cursorTs={ms(day.ts)}
            onJump={(ts) => pinAt(dayIndexAt(days, ts))}
          />

          <Section n={6} title="Months" sub={`每月收益 · 框出的是达到 ${pct(cfg.monthly_target, 0)} 目标的月份 · 悬停看基准`} />
          <MonthlyGrid monthly={result.metrics.monthly} target={cfg.monthly_target} benchmark={cfg.benchmark} />
        </>
      )}

      {!result && !running && !error && (
        <p className="hint">No run yet. Pick symbols and a strategy, then press Run.</p>
      )}
    </div>
  )
}
