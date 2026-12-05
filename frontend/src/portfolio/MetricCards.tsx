/**
 * The run's headline numbers. Same `.cards` / `.card` classes as the single-symbol
 * backtest page, so the two read alike.
 */
import type { PortfolioMetrics } from '@/bindings/PortfolioMetrics'
import { money, pct, signedPct } from '@/format'

type Tone = 'good' | 'bad' | 'flat'

function Card({ label, value, tone, note }: { label: string; value: string; tone: Tone; note: string }) {
  return (
    <div className="card">
      <div className="card-label">{label}</div>
      <div className={`card-value ${tone}`}>{value}</div>
      <div className="card-note">{note}</div>
    </div>
  )
}

const sign = (x: number): Tone => (x > 0 ? 'good' : x < 0 ? 'bad' : 'flat')

type Props = {
  metrics: PortfolioMetrics
  target: number
  benchmark: string | null
  /** The run's weekly fill cap, `null` when there was none. */
  maxTradesPerWeek: number | null
  /** How many staggered sleeves the book is split into; the cap applies inside each one. */
  sleeves: number
}

export function MetricCards({ metrics: m, target, benchmark, maxTradesPerWeek, sleeves }: Props) {
  const vsBench = m.benchmark_return != null ? m.total_return - m.benchmark_return : null
  // Run files older than the field load without it; 0 there means "not measured".
  const busiest = m.max_trades_in_week ?? 0
  return (
    <div className="cards">
      <Card label="Total return" value={signedPct(m.total_return)} tone={sign(m.total_return)} note="after fees and slippage" />
      <Card label="CAGR" value={signedPct(m.cagr)} tone={sign(m.cagr)} note="annualised, 252 sessions a year" />
      <Card
        label="Max drawdown"
        value={pct(m.max_drawdown)}
        tone={m.max_drawdown > 0.25 ? 'bad' : 'flat'}
        note="worst peak to trough"
      />
      <Card
        label="Sharpe"
        value={m.sharpe.toFixed(2)}
        tone={m.sharpe >= 1 ? 'good' : m.sharpe >= 0 ? 'flat' : 'bad'}
        note="annualised, daily returns, no risk-free rate"
      />
      <Card
        label="Trades"
        value={String(m.num_trades)}
        tone="flat"
        note={m.num_trades ? `closed lots · win rate ${pct(m.win_rate, 0)}` : 'no closed lots'}
      />
      <Card
        label="Profit factor"
        value={m.profit_factor == null ? '∞' : m.profit_factor.toFixed(2)}
        tone={m.profit_factor == null || m.profit_factor >= 1 ? 'good' : 'bad'}
        note="gross wins / gross losses, closed lots"
      />
      <Card label="Fees" value={money(m.total_fees)} tone="flat" note="commission, both sides" />
      <Card
        label="Turnover"
        value={`${m.turnover.toFixed(1)}×`}
        tone="flat"
        note={`traded notional / mean equity · avg gross ${pct(m.avg_gross_exposure, 0)}`}
      />
      <Card
        label={benchmark ? `${benchmark} buy and hold` : 'Benchmark'}
        value={m.benchmark_return != null ? signedPct(m.benchmark_return) : '—'}
        tone="flat"
        note={vsBench != null ? `you ${vsBench >= 0 ? 'beat' : 'trail'} it by ${signedPct(vsBench)}` : 'no benchmark in this run'}
      />
      <Card
        label={`Months ≥ ${pct(target, 0)}`}
        value={`${m.months_hitting_target} / ${m.monthly.length}`}
        tone={m.months_hitting_target > 0 ? 'good' : 'flat'}
        note={`best ${signedPct(m.best_month)} · worst ${signedPct(m.worst_month)}`}
      />
      <Card
        label="Busiest week"
        value={busiest > 0 ? `${busiest} fills` : 'n/a'}
        tone="flat"
        note={maxTradesPerWeek == null ? 'no cap' : sleeves > 1 ? `whole account · cap ${maxTradesPerWeek} per week inside each of ${sleeves} sleeves` : `cap ${maxTradesPerWeek} per week`}
      />
    </div>
  )
}
