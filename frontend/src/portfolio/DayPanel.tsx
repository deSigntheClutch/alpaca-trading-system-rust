/**
 * Everything about the cursor day: the book at the close, what the strategy
 * decided at that close, what filled at that morning's open, and the positions.
 *
 * Reading order matters for "no look-ahead" intuition: fills listed here happened
 * at this day's open and came from the previous close's decision (`decided_ts`);
 * the notes are this close's decision, which fills tomorrow.
 */
import type { PortfolioDay } from '@/bindings/PortfolioDay'
import { date, money, pct, price, qty, signedMoney, signedPct } from '@/format'
import { ms } from './api'

type Props = {
  day: PortfolioDay
  /** The session before, or null on the first day (change is then vs starting cash). */
  prev: PortfolioDay | null
  startingCash: number
  benchmark: string | null
}

export function DayPanel({ day, prev, startingCash, benchmark }: Props) {
  const base = prev?.equity ?? startingCash
  const change = day.equity / base - 1
  const total = day.equity / startingCash - 1
  const positions = [...day.positions].sort((a, b) => Math.abs(b.weight) - Math.abs(a.weight))
  // Scale the weight bars to the biggest holding of the day, so a 10% name in a
  // ten-name book is still visible.
  // Cash is a position too: it gets a row and shares the weight-bar scale, so a
  // half-invested book visibly shows half its bars in cash.
  const cashWeight = day.equity > 0 ? day.cash / day.equity : 0
  const maxW = Math.max(0.0001, Math.abs(cashWeight), ...positions.map((p) => Math.abs(p.weight)))

  return (
    <div className="two pf-day">
      <div className="pane">
        <h3>
          {date(ms(day.ts))}
          <span className={`pf-chip ${change >= 0 ? 'pos' : 'neg'}`}>{signedPct(change)} day</span>
        </h3>
        <div className="kv">
          <span className="dim">Equity</span>
          <strong>{money(day.equity)}</strong>
          <span className="dim">Since start</span>
          <span className={total >= 0 ? 'pos' : 'neg'}>{signedPct(total)}</span>
          <span className="dim">Cash</span>
          <span>{money(day.cash)}</span>
          <span className="dim">Exposure</span>
          <span>
            gross {pct(day.gross_exposure, 1)} · net {pct(day.net_exposure, 1)}
          </span>
          {day.benchmark_equity != null && (
            <>
              <span className="dim">{benchmark ?? 'Benchmark'}</span>
              <span>
                {money(day.benchmark_equity)}{' '}
                <span className="dim">({signedPct(day.benchmark_equity / startingCash - 1)})</span>
              </span>
            </>
          )}
        </div>

        <div className="field-label">Decided at this close (fills at the next open)</div>
        {day.notes.length === 0 ? (
          <p className="hint">No changes decided this day.</p>
        ) : (
          <ul className="pf-notes">
            {day.notes.map((n, i) => (
              <li key={i}>{n}</li>
            ))}
          </ul>
        )}

        <div className="field-label">Filled at this open</div>
        {day.fills.length === 0 ? (
          <p className="hint">No fills this day.</p>
        ) : (
          <div className="scroll">
            <table>
              <thead>
                <tr>
                  <th>Symbol</th>
                  <th>Side</th>
                  <th className="num">Qty</th>
                  <th className="num">Price</th>
                  <th className="num">Notional</th>
                  <th className="num">Fee</th>
                  <th>Reason</th>
                </tr>
              </thead>
              <tbody>
                {day.fills.map((f, i) => (
                  <tr key={`${f.symbol}-${i}`}>
                    <td>
                      <strong>{f.symbol}</strong>
                    </td>
                    <td className={f.side === 'Buy' ? 'buy' : 'sell'}>{f.side}</td>
                    <td className="num">{qty(f.qty)}</td>
                    <td className="num">{price(f.price)}</td>
                    <td className="num">{money(f.notional)}</td>
                    <td className="num">{money(f.fee)}</td>
                    <td className="pf-reason" title={`decided ${date(ms(f.decided_ts))}`}>
                      {f.reason}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>

      <div className="pane">
        <h3>
          Positions at the close <span className="dim">{positions.length}</span>
        </h3>
        <div className="scroll">
            <table>
              <thead>
                <tr>
                  <th>Symbol</th>
                  <th className="num">Qty</th>
                  <th className="num">Price</th>
                  <th className="num">Value</th>
                  <th>Weight</th>
                  <th className="num">Avg cost</th>
                  <th className="num">Unrealized</th>
                </tr>
              </thead>
              <tbody>
                {positions.map((p) => (
                  <tr key={p.symbol}>
                    <td>
                      <strong>{p.symbol}</strong>
                      {p.qty < 0 && <span className="tag sell pf-short">short</span>}
                    </td>
                    <td className="num">{qty(Math.abs(p.qty))}</td>
                    <td className="num">{price(p.price)}</td>
                    <td className="num">{money(p.value)}</td>
                    <td>
                      <span className="pf-wbar">
                        <span
                          className={p.weight >= 0 ? 'pf-wfill' : 'pf-wfill short'}
                          style={{ width: `${(Math.abs(p.weight) / maxW) * 100}%` }}
                        />
                      </span>
                      {pct(p.weight, 1)}
                    </td>
                    <td className="num">{price(p.avg_cost)}</td>
                    <td className={`num ${p.unrealized_pnl >= 0 ? 'pos' : 'neg'}`}>{signedMoney(p.unrealized_pnl)}</td>
                  </tr>
                ))}
                <tr className="pf-cash">
                  <td>
                    <strong>Cash</strong>
                    {positions.length === 0 && <span className="dim"> · no positions held</span>}
                  </td>
                  <td className="num"></td>
                  <td className="num"></td>
                  <td className="num">{money(day.cash)}</td>
                  <td>
                    <span className="pf-wbar">
                      <span
                        className={cashWeight >= 0 ? 'pf-wfill cash' : 'pf-wfill short'}
                        style={{ width: `${(Math.abs(cashWeight) / maxW) * 100}%` }}
                      />
                    </span>
                    {pct(cashWeight, 1)}
                  </td>
                  <td className="num"></td>
                  <td className="num"></td>
                </tr>
              </tbody>
            </table>
          </div>
      </div>
    </div>
  )
}
