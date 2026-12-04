/**
 * Calendar-month returns: one row per year, Jan..Dec, plus the year compounded
 * from its months. Colour is the sign, strength is |return| (full at 10%). A cell
 * that reached the monthly target gets an outline. Hover a cell for the benchmark.
 */
import type { MonthlyReturn } from '@/bindings/MonthlyReturn'
import { signedPct } from '@/format'

const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec']

function shade(r: number): string {
  const a = 0.08 + Math.min(1, Math.abs(r) / 0.1) * 0.55
  return r >= 0 ? `rgba(26, 127, 55, ${a})` : `rgba(207, 34, 46, ${a})`
}

export function MonthlyGrid({ monthly, target, benchmark }: { monthly: MonthlyReturn[]; target: number; benchmark: string | null }) {
  const byYear = new Map<string, (MonthlyReturn | undefined)[]>()
  for (const m of monthly) {
    const [y, mm] = m.month.split('-')
    const row = byYear.get(y) ?? new Array<MonthlyReturn | undefined>(12).fill(undefined)
    row[Number(mm) - 1] = m
    byYear.set(y, row)
  }
  const years = [...byYear.keys()].sort()
  if (years.length === 0) return <p className="hint">No complete month in this run.</p>

  return (
    <div className="scroll">
      <table className="pf-months">
        <thead>
          <tr>
            <th>Year</th>
            {MONTHS.map((m) => (
              <th key={m} className="num">
                {m}
              </th>
            ))}
            <th className="num">Year</th>
          </tr>
        </thead>
        <tbody>
          {years.map((y) => {
            const row = byYear.get(y) ?? []
            const year = row.reduce((a, m) => (m ? a * (1 + m.ret) : a), 1) - 1
            return (
              <tr key={y}>
                <td>
                  <strong>{y}</strong>
                </td>
                {row.map((m, i) =>
                  m ? (
                    <td
                      key={i}
                      className={`num${m.ret >= target ? ' pf-hit' : ''}`}
                      style={{ background: shade(m.ret) }}
                      title={
                        m.benchmark_ret != null
                          ? `${benchmark ?? 'benchmark'} ${signedPct(m.benchmark_ret)}`
                          : 'no benchmark'
                      }
                    >
                      {signedPct(m.ret)}
                    </td>
                  ) : (
                    <td key={i} className="num dim">
                      ·
                    </td>
                  ),
                )}
                <td className={`num ${year >= 0 ? 'pos' : 'neg'}`}>
                  <strong>{signedPct(year)}</strong>
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
    </div>
  )
}
