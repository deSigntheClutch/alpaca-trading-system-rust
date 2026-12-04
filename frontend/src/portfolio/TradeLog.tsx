/**
 * Round trips (one row per FIFO lot) that had started by the cursor day, newest
 * entry first. The log grows as you scrub, like a blotter.
 *
 * A lot that was still open at the cursor but closed later is shown as "open then",
 * with its eventual exit greyed out: useful to learn from, but visibly not something
 * the strategy knew on that day. Click a row to move the cursor to its exit (or its
 * entry, for a lot that never closed).
 */
import type { Trade } from '@/bindings/Trade'
import { date, price, qty, signedMoney, signedPct } from '@/format'
import { ms } from './api'

type Props = {
  trades: Trade[]
  /** Cursor day, epoch millis. */
  cursorTs: number
  onJump: (ts: number) => void
}

/** `side` is being added to `Trade` in Rust; older runs and bindings lack it. */
const sideOf = (t: Trade): string => (t as Trade & { side?: string }).side ?? 'long'

export function TradeLog({ trades, cursorTs, onJump }: Props) {
  const rows = trades
    .filter((t) => ms(t.entry_ts) <= cursorTs)
    .sort((a, b) => ms(b.entry_ts) - ms(a.entry_ts))

  if (rows.length === 0) return <p className="hint">No trades by this day.</p>

  return (
    <div className="scroll pf-log">
      <table>
        <thead>
          <tr>
            <th>Side</th>
            <th>Symbol</th>
            <th>Entry</th>
            <th>Exit</th>
            <th className="num">Qty</th>
            <th className="num">P&amp;L</th>
            <th className="num">P&amp;L %</th>
            <th>Reasons</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((t, i) => {
            const exit = t.exit_ts != null ? ms(t.exit_ts) : null
            const later = exit != null && exit > cursorTs
            const side = sideOf(t)
            return (
              <tr key={`${t.symbol}-${ms(t.entry_ts)}-${i}`} onClick={() => onJump(exit ?? ms(t.entry_ts))}>
                <td className={side === 'short' ? 'sell' : 'buy'}>{side}</td>
                <td>
                  <strong>{t.symbol}</strong>
                </td>
                <td>
                  {date(ms(t.entry_ts))} <span className="dim">@ {price(t.entry_price)}</span>
                </td>
                <td className={later ? 'dim' : ''}>
                  {exit == null ? (
                    <span className="tag open">open</span>
                  ) : (
                    <>
                      {later && <span className="tag open">open then</span>} {date(exit)}{' '}
                      <span className="dim">@ {t.exit_price != null ? price(t.exit_price) : '—'}</span>
                    </>
                  )}
                </td>
                <td className="num">{qty(t.qty)}</td>
                <td className={`num ${later ? 'dim' : t.pnl >= 0 ? 'pos' : 'neg'}`}>{signedMoney(t.pnl)}</td>
                <td className={`num ${later ? 'dim' : t.pnl_pct >= 0 ? 'pos' : 'neg'}`}>{signedPct(t.pnl_pct)}</td>
                <td className="pf-reason" title={`in: ${t.entry_reason}\nout: ${t.exit_reason || '—'}`}>
                  {t.entry_reason}
                  {t.exit_reason && <span className="dim"> → {t.exit_reason}</span>}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
    </div>
  )
}
