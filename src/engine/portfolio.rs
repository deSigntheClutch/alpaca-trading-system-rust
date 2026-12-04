//! Portfolio backtest (#117): many symbols, one cash account, a strategy that answers
//! with target **weights** for the whole book. Pure and sync: no ports, no async, no
//! clock. The caller loads every symbol's full daily series and passes them in; this
//! module decides what the strategy may see each day and how its orders fill.
//!
//! One decision day `t`, in this order:
//!
//! 1. **Fill** the orders decided on an earlier day at `t`'s **open**, moved against
//!    the trader by `slippage_bps`, paying `fee_bps` of notional. A symbol with no bar
//!    at `t` keeps its order pending until its next bar.
//! 2. **Mark** every position at its last known close; equity = cash + Σ qty·close.
//! 3. **Data ends**: a position whose series has no bar after `t` (while the calendar
//!    goes on) is closed at `t`'s close, with slippage and fee. This is a convenience,
//!    not a model of a delisting: a real one can halt at a very different price. The
//!    universe is whatever symbols the caller passes, so the usual survivorship caveat
//!    applies: names that died before the bar files were written are not in it.
//! 4. **Context**: each symbol with a bar at or before `t` contributes a slice of its
//!    last `lookback()` bars. Nothing after `t` is reachable, which is what pins
//!    no-look-ahead (`portfolio_never_looks_ahead`).
//! 5. **Targets → orders**: dedupe, clamp shorts when they are off, scale the book down
//!    to `max_gross`, close what the book left out, then size each order on `t`'s close
//!    and equity. Orders wait for the next open; nothing ever fills at a price the
//!    decision saw.
//! 6. **Record** the day: positions, the fills of steps 1 and 3, the notes.
//!
//! Simplifications, stated so nobody reads more into the numbers than is there:
//! - Gross is capped when the order is **sized** (at the close). The fill happens at
//!   the next open, so the cash spent can differ from the plan by the overnight move
//!   plus slippage and fee. There is no cash-affordability cut at the fill, so cash can
//!   dip a few bps below zero on a fully invested book. That is the price of keeping
//!   every target weight honest instead of silently trimming the last order.
//! - Shorts: the sale proceeds go to cash, and there is no borrow fee, no margin
//!   interest, no locate and no recall. A short book here is cheaper than a real one.
//! - Cash earns nothing.
//! - Orders decided on the last day are left unfilled (there is no next open), and the
//!   last day says so in a note. They are not filled at the close.
//! - The strategy cannot see that a symbol's data is about to end; on its last day it
//!   may still target it. Such an order is dropped with a note the next day.

use std::collections::{BTreeMap, HashMap};

use crate::domain::dto::Trade;
use crate::domain::portfolio::{
    FillRecord, MonthlyReturn, PortfolioDay, PortfolioMetrics, PositionSnap,
};
use crate::domain::types::{Bar, Symbol};
use crate::engine::backtest::Window;
use crate::engine::metrics::{self, LotBook, SignedFill, SESSIONS_PER_YEAR};
use crate::traits::{PortfolioStrategy, StrategyContext};

/// Share counts below this are dust from f64 arithmetic and count as flat.
const QTY_EPS: f64 = 1e-9;

/// Knobs of one run. Money is `f64`, as in the single-symbol sim: a what-if over
/// history, where rounding is immaterial; the live order path stays `Decimal`.
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioConfig {
    pub starting_cash: f64,
    /// Commission per side, basis points of notional.
    pub fee_bps: f64,
    /// Fill offset against the trader, basis points of the open.
    pub slippage_bps: f64,
    /// Cap on Σ|weight| of a target book.
    pub max_gross: f64,
    /// When false, negative target weights are clamped to 0.
    pub allow_short: bool,
    /// Orders smaller than this fraction of equity are skipped. A close to weight 0 is
    /// never skipped, so a position cannot be stranded as dust.
    pub min_trade_pct: f64,
    /// Only for `PortfolioMetrics::months_hitting_target`; nothing else reads it.
    pub monthly_target: f64,
}

/// What `run_portfolio` produces; the caller wraps it into a `PortfolioResult`.
#[derive(Debug, Clone)]
pub struct PortfolioRun {
    pub days: Vec<PortfolioDay>,
    pub trades: Vec<Trade>,
    pub metrics: PortfolioMetrics,
    /// First and last decision day, epoch millis; `(0, 0)` when there was none.
    pub window: (i64, i64),
    /// Symbols with no bar inside the window, left out of the run.
    pub skipped_symbols: Vec<String>,
}

/// An order sized at a close, waiting for the symbol's next open.
#[derive(Debug, Clone)]
struct Pending {
    /// Signed shares: positive buys, negative sells or shorts.
    qty: f64,
    reason: String,
    decided_ts: i64,
}

/// Everything the run tracks per symbol. `ptr` is the number of bars with
/// `ts <= today`; it only moves forward, so the run is O(total bars) in the series.
struct Book<'a> {
    symbol: Symbol,
    series: &'a [Bar],
    ptr: usize,
    last_close: f64,
    qty: f64,
    pending: Option<Pending>,
    lots: LotBook,
    /// The weight last decided for this symbol, for the "12.0% → 20.0%" notes.
    last_target: f64,
}

impl Book<'_> {
    fn has_bar(&self, t: i64) -> bool {
        self.ptr > 0 && self.series[self.ptr - 1].ts == t
    }

    /// The series ended on an earlier day: no bar today and none to come.
    fn ended_before(&self, t: i64) -> bool {
        self.ptr == self.series.len() && self.series.last().is_some_and(|b| b.ts < t)
    }

    fn held(&self) -> bool {
        self.qty.abs() > QTY_EPS
    }
}

/// Run `strategy` over the decision days `window` selects. `bars` is each symbol's
/// full stored series, oldest first; bars before the window are history the strategy
/// may look back on. `benchmark` is an optional buy-and-hold series drawn beside the
/// equity curve (not traded).
pub fn run_portfolio(
    bars: &HashMap<Symbol, Vec<Bar>>,
    strategy: &dyn PortfolioStrategy,
    cfg: &PortfolioConfig,
    window: Window,
    benchmark: Option<&[Bar]>,
) -> PortfolioRun {
    // The calendar is the union of every symbol's sessions, so a 24/7 symbol mixed
    // with stocks adds weekend days on which the stocks simply have no bar.
    let mut calendar: Vec<i64> = bars.values().flatten().map(|b| b.ts).collect();
    calendar.sort_unstable();
    calendar.dedup();
    let calendar_end = calendar.last().copied();
    let decision_days: Vec<i64> = match window {
        Window::Days(d) => calendar[calendar.len().saturating_sub(d)..].to_vec(),
        Window::Range { start, end } => calendar
            .iter()
            .copied()
            .filter(|&ts| ts >= start && ts < end)
            .collect(),
    };

    let mut names: Vec<&Symbol> = bars.keys().collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));

    let (Some(&first_day), Some(&last_day)) = (decision_days.first(), decision_days.last()) else {
        return empty_run(names.iter().map(|s| s.to_string()).collect());
    };

    let mut skipped_symbols = Vec::new();
    let mut books: Vec<Book> = Vec::new();
    for sym in names {
        let series = bars[sym].as_slice();
        let ptr = series.partition_point(|b| b.ts < first_day);
        if ptr < series.len() && series[ptr].ts <= last_day {
            books.push(Book {
                symbol: sym.clone(),
                series,
                ptr,
                last_close: if ptr > 0 { series[ptr - 1].close } else { 0.0 },
                qty: 0.0,
                pending: None,
                lots: LotBook::new(sym.as_str()),
                last_target: 0.0,
            });
        } else {
            skipped_symbols.push(sym.to_string());
        }
    }
    let index: HashMap<Symbol, usize> = books
        .iter()
        .enumerate()
        .map(|(i, b)| (b.symbol.clone(), i))
        .collect();

    let lookback = strategy.lookback().max(1);
    let mut cash = cfg.starting_cash;
    let mut days: Vec<PortfolioDay> = Vec::with_capacity(decision_days.len());
    let mut trades: Vec<Trade> = Vec::new();
    let mut total_fees = 0.0;
    let mut traded_notional = 0.0;

    let bench = benchmark.unwrap_or(&[]);
    let mut bench_ptr = 0usize;
    let mut bench_last: Option<f64> = None;
    let mut bench_base: Option<f64> = None;

    for (day_index, &t) in decision_days.iter().enumerate() {
        let mut fills: Vec<FillRecord> = Vec::new();
        let mut notes: Vec<String> = Vec::new();

        for b in books.iter_mut() {
            while b.ptr < b.series.len() && b.series[b.ptr].ts <= t {
                b.ptr += 1;
            }
        }

        // 1. Yesterday's (or an earlier day's) orders fill at today's open.
        for b in books.iter_mut() {
            let Some(p) = b.pending.take() else { continue };
            if b.has_bar(t) {
                let open = b.series[b.ptr - 1].open;
                let fill = execute(b, &mut cash, cfg, p.qty, open, t, p.decided_ts, p.reason);
                total_fees += fill.0.fee;
                traded_notional += fill.0.notional;
                fills.push(fill.0);
                trades.extend(fill.1);
            } else if b.ended_before(t) {
                notes.push(format!("{}: data ended, order not filled", b.symbol));
            } else {
                b.pending = Some(p); // no bar today: wait for the next one
            }
        }

        // 2. Mark to market.
        for b in books.iter_mut() {
            if b.has_bar(t) {
                b.last_close = b.series[b.ptr - 1].close;
            }
        }

        // 3. A position whose data ends today is closed at today's close. Not on the
        //    calendar's last day: there every series "ends", and that is just the
        //    edge of the data, not a delisting.
        if calendar_end.is_some_and(|end| t < end) {
            for b in books.iter_mut() {
                if b.held() && b.ptr == b.series.len() {
                    let qty = -b.qty;
                    let close = b.last_close;
                    let reason = "data ends, closed at last close".to_string();
                    let fill = execute(b, &mut cash, cfg, qty, close, t, t, reason);
                    total_fees += fill.0.fee;
                    traded_notional += fill.0.notional;
                    fills.push(fill.0);
                    trades.extend(fill.1);
                    b.pending = None;
                    b.last_target = 0.0;
                    notes.push(format!("{}: data ends, closed at last close", b.symbol));
                }
            }
        }
        let equity = cash + books.iter().map(|b| b.qty * b.last_close).sum::<f64>();

        // 4. What the strategy may see: slices up to today, at most `lookback` long.
        let mut ctx_bars: HashMap<Symbol, &[Bar]> = HashMap::with_capacity(books.len());
        let mut positions: HashMap<Symbol, f64> = HashMap::new();
        for b in &books {
            if b.ptr > 0 && !b.ended_before(t) {
                let lo = b.ptr.saturating_sub(lookback);
                ctx_bars.insert(b.symbol.clone(), &b.series[lo..b.ptr]);
            }
            if b.held() {
                positions.insert(b.symbol.clone(), b.qty);
            }
        }
        let ctx = StrategyContext {
            ts: t,
            bars: &ctx_bars,
            positions: &positions,
            equity,
            day_index,
        };

        // 5. Targets → orders for the next open.
        if let Some(book) = strategy.targets(&ctx) {
            let want = shape_book(book, &books, &index, cfg, &mut notes);
            if equity <= 0.0 {
                notes.push("equity is not positive: no new orders".to_string());
            } else {
                let mut no_bar: Vec<String> = Vec::new();
                for (i, (w, reason)) in want {
                    let b = &mut books[i];
                    if !b.has_bar(t) {
                        if w != 0.0 || b.held() {
                            no_bar.push(b.symbol.to_string());
                        }
                        continue;
                    }
                    if (w - b.last_target).abs() > 1e-9 {
                        notes.push(format!(
                            "{}: {:.1}% → {:.1}% — {}",
                            b.symbol,
                            b.last_target * 100.0,
                            w * 100.0,
                            reason
                        ));
                    }
                    b.last_target = w;
                    let close = b.last_close;
                    if close <= 0.0 {
                        continue;
                    }
                    let delta = w * equity / close - b.qty;
                    if delta.abs() <= QTY_EPS {
                        continue;
                    }
                    let closing = w == 0.0;
                    if !closing && (delta * close).abs() < cfg.min_trade_pct * equity {
                        continue;
                    }
                    b.pending = Some(Pending {
                        qty: delta,
                        reason,
                        decided_ts: t,
                    });
                }
                notes.extend(no_bar_notes(no_bar));
            }
        }

        // 6. The day's record.
        while bench_ptr < bench.len() && bench[bench_ptr].ts <= t {
            bench_last = Some(bench[bench_ptr].close);
            bench_ptr += 1;
        }
        if bench_base.is_none() {
            bench_base = bench_last.filter(|c| *c > 0.0);
        }
        let benchmark_equity = match (bench_base, bench_last) {
            (Some(base), Some(last)) => Some(cfg.starting_cash * last / base),
            _ => None,
        };
        days.push(record_day(t, cash, &books, fills, notes, benchmark_equity));
    }

    let unfilled = books.iter().filter(|b| b.pending.is_some()).count();
    if unfilled > 0 {
        if let Some(d) = days.last_mut() {
            d.notes
                .push(format!("{unfilled} orders not filled: run ended"));
        }
    }

    for b in books {
        let last_close = b.last_close;
        trades.extend(b.lots.finish(last_day, last_close));
    }
    trades.sort_by(|a, b| {
        (a.entry_ts, &a.symbol, a.exit_ts.unwrap_or(i64::MAX)).cmp(&(
            b.entry_ts,
            &b.symbol,
            b.exit_ts.unwrap_or(i64::MAX),
        ))
    });

    let metrics = summarize(&days, &trades, total_fees, traded_notional, cfg);
    PortfolioRun {
        days,
        trades,
        metrics,
        window: (first_day, last_day),
        skipped_symbols,
    }
}

/// Turn the strategy's raw book into `book index → (weight, reason)`: last entry per
/// symbol wins, unknown symbols and non-finite weights are dropped, shorts clamped
/// when they are off, the whole book scaled down to `max_gross`, and every held
/// symbol the book left out targeted at 0. Every adjustment leaves a note.
fn shape_book(
    book: Vec<crate::traits::Target>,
    books: &[Book],
    index: &HashMap<Symbol, usize>,
    cfg: &PortfolioConfig,
    notes: &mut Vec<String>,
) -> BTreeMap<usize, (f64, String)> {
    let mut want: BTreeMap<usize, (f64, String)> = BTreeMap::new();
    for target in book {
        let Some(&i) = index.get(&target.symbol) else {
            notes.push(format!("{}: not in this run, ignored", target.symbol));
            continue;
        };
        let mut w = target.weight;
        if !w.is_finite() {
            notes.push(format!(
                "{}: weight is not a number, ignored",
                target.symbol
            ));
            continue;
        }
        if w < 0.0 && !cfg.allow_short {
            notes.push(format!(
                "{}: short clamped to 0 (shorts off)",
                target.symbol
            ));
            w = 0.0;
        }
        want.insert(i, (w, target.reason));
    }

    let gross: f64 = want.values().map(|(w, _)| w.abs()).sum();
    if gross > cfg.max_gross + 1e-12 && gross > 0.0 {
        let scale = cfg.max_gross / gross;
        notes.push(format!(
            "gross {:.1}% above the {:.1}% cap: weights scaled by {:.3}",
            gross * 100.0,
            cfg.max_gross * 100.0,
            scale
        ));
        for (w, _) in want.values_mut() {
            *w *= scale;
        }
    }

    for (i, b) in books.iter().enumerate() {
        if b.held() && !want.contains_key(&i) {
            want.insert(i, (0.0, "not in the target book".to_string()));
        }
    }
    want
}

/// "SYM: no bar today, skipped", one line per symbol; collapsed into one line when
/// many are affected (stocks on a weekend in a book that also holds crypto), so the
/// day panel is not a wall of identical lines.
fn no_bar_notes(symbols: Vec<String>) -> Vec<String> {
    const MAX_LINES: usize = 5;
    if symbols.len() <= MAX_LINES {
        return symbols
            .into_iter()
            .map(|s| format!("{s}: no bar today, skipped"))
            .collect();
    }
    vec![format!(
        "{} symbols have no bar today, skipped: {}",
        symbols.len(),
        symbols.join(", ")
    )]
}

/// Execute `qty` signed shares of `b` at `base` (an open, or the close when its data
/// ends): slippage against the trader, fee per side, cash and lots updated. Returns
/// the fill record and the lots it closed.
#[allow(clippy::too_many_arguments)]
fn execute(
    b: &mut Book,
    cash: &mut f64,
    cfg: &PortfolioConfig,
    qty: f64,
    base: f64,
    ts: i64,
    decided_ts: i64,
    reason: String,
) -> (FillRecord, Vec<Trade>) {
    let slip = cfg.slippage_bps / 10_000.0;
    let price = if qty > 0.0 {
        base * (1.0 + slip)
    } else {
        base * (1.0 - slip)
    };
    let notional = qty.abs() * price;
    let fee = notional * cfg.fee_bps / 10_000.0;
    *cash -= qty * price; // a sell or short adds the proceeds
    *cash -= fee;
    b.qty += qty;
    if b.qty.abs() <= QTY_EPS {
        b.qty = 0.0;
    }
    let closed = b.lots.apply(&SignedFill {
        ts,
        qty,
        price,
        fee,
        reason: reason.clone(),
    });
    let record = FillRecord {
        symbol: b.symbol.to_string(),
        side: if qty > 0.0 { "Buy" } else { "Sell" }.to_string(),
        qty: qty.abs(),
        price,
        fee,
        notional,
        decided_ts,
        reason,
    };
    (record, closed)
}

fn record_day(
    ts: i64,
    cash: f64,
    books: &[Book],
    fills: Vec<FillRecord>,
    notes: Vec<String>,
    benchmark_equity: Option<f64>,
) -> PortfolioDay {
    let equity = cash + books.iter().map(|b| b.qty * b.last_close).sum::<f64>();
    let frac = |v: f64| if equity > 0.0 { v / equity } else { 0.0 };
    let mut positions = Vec::new();
    let (mut gross, mut net) = (0.0, 0.0);
    for b in books.iter().filter(|b| b.held()) {
        let value = b.qty * b.last_close;
        let avg_cost = b.lots.avg_cost();
        gross += value.abs();
        net += value;
        positions.push(PositionSnap {
            symbol: b.symbol.to_string(),
            qty: b.qty,
            price: b.last_close,
            value,
            weight: frac(value),
            avg_cost,
            unrealized_pnl: (b.last_close - avg_cost) * b.qty,
        });
    }
    PortfolioDay {
        ts,
        equity,
        cash,
        gross_exposure: frac(gross),
        net_exposure: frac(net),
        positions,
        fills,
        notes,
        benchmark_equity,
    }
}

fn empty_run(skipped_symbols: Vec<String>) -> PortfolioRun {
    PortfolioRun {
        days: Vec::new(),
        trades: Vec::new(),
        metrics: PortfolioMetrics {
            total_return: 0.0,
            cagr: 0.0,
            max_drawdown: 0.0,
            sharpe: 0.0,
            num_trades: 0,
            win_rate: 0.0,
            profit_factor: None,
            total_fees: 0.0,
            turnover: 0.0,
            avg_gross_exposure: 0.0,
            benchmark_return: None,
            monthly: Vec::new(),
            best_month: 0.0,
            worst_month: 0.0,
            months_hitting_target: 0,
        },
        window: (0, 0),
        skipped_symbols,
    }
}

fn mean(xs: impl Iterator<Item = f64>) -> f64 {
    let (sum, n) = xs.fold((0.0, 0usize), |(s, n), x| (s + x, n + 1));
    if n == 0 {
        0.0
    } else {
        sum / n as f64
    }
}

/// The summary numbers. Trade statistics count closed lots only, as in the
/// single-symbol backtest; open lots are listed in `trades` but not counted.
fn summarize(
    days: &[PortfolioDay],
    trades: &[Trade],
    total_fees: f64,
    traded_notional: f64,
    cfg: &PortfolioConfig,
) -> PortfolioMetrics {
    let start = cfg.starting_cash;
    let curve: Vec<f64> = days.iter().map(|d| d.equity).collect();
    let final_equity = curve.last().copied().unwrap_or(start);
    let total_return = if start > 0.0 {
        final_equity / start - 1.0
    } else {
        0.0
    };
    let cagr = if curve.len() < 2 || start <= 0.0 {
        0.0
    } else if final_equity <= 0.0 {
        -1.0
    } else {
        (final_equity / start).powf(SESSIONS_PER_YEAR / (curve.len() - 1) as f64) - 1.0
    };

    let closed: Vec<&Trade> = trades.iter().filter(|t| t.exit_ts.is_some()).collect();
    let wins = closed.iter().filter(|t| t.pnl > 0.0).count();
    let gross_wins: f64 = closed.iter().filter(|t| t.pnl > 0.0).map(|t| t.pnl).sum();
    let gross_losses: f64 = -closed
        .iter()
        .filter(|t| t.pnl < 0.0)
        .map(|t| t.pnl)
        .sum::<f64>();

    let mean_equity = mean(curve.iter().copied());
    let benchmark_return = days
        .last()
        .and_then(|d| d.benchmark_equity)
        .filter(|_| start > 0.0)
        .map(|b| b / start - 1.0);

    let monthly = monthly_returns(days, start);
    let rets = || monthly.iter().map(|m| m.ret);
    PortfolioMetrics {
        total_return,
        cagr,
        max_drawdown: metrics::max_drawdown(&curve),
        sharpe: metrics::sharpe(&curve),
        num_trades: closed.len() as u32,
        win_rate: if closed.is_empty() {
            0.0
        } else {
            wins as f64 / closed.len() as f64
        },
        profit_factor: (gross_losses > 0.0).then(|| gross_wins / gross_losses),
        total_fees,
        turnover: if mean_equity > 0.0 {
            traded_notional / mean_equity
        } else {
            0.0
        },
        avg_gross_exposure: mean(days.iter().map(|d| d.gross_exposure)),
        benchmark_return,
        best_month: rets().reduce(f64::max).unwrap_or(0.0),
        worst_month: rets().reduce(f64::min).unwrap_or(0.0),
        months_hitting_target: rets().filter(|r| *r >= cfg.monthly_target).count() as u32,
        monthly,
    }
}

fn month_of(ts: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts)
        .map(|d| d.format("%Y-%m").to_string())
        .unwrap_or_default()
}

/// Calendar months (UTC) of the run: each month's return runs from the last equity
/// of the previous month (the starting cash for the first) to its own last equity.
/// The benchmark is scaled to the starting cash on its first day, so the same base
/// works for it.
fn monthly_returns(days: &[PortfolioDay], starting_cash: f64) -> Vec<MonthlyReturn> {
    // (month, last equity, last benchmark equity seen in the month)
    let mut ends: Vec<(String, f64, Option<f64>)> = Vec::new();
    for d in days {
        let m = month_of(d.ts);
        match ends.last_mut() {
            Some(last) if last.0 == m => {
                last.1 = d.equity;
                if d.benchmark_equity.is_some() {
                    last.2 = d.benchmark_equity;
                }
            }
            _ => ends.push((m, d.equity, d.benchmark_equity)),
        }
    }
    let ratio = |now: f64, before: f64| {
        if before > 0.0 {
            now / before - 1.0
        } else {
            0.0
        }
    };
    let mut prev_eq = starting_cash;
    let mut prev_bench = starting_cash;
    ends.into_iter()
        .map(|(month, eq, bench)| {
            let r = MonthlyReturn {
                month,
                ret: ratio(eq, prev_eq),
                benchmark_ret: bench.map(|b| ratio(b, prev_bench)),
            };
            prev_eq = eq;
            if let Some(b) = bench {
                prev_bench = b;
            }
            r
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::Target;
    use std::sync::Mutex;

    const DAY: i64 = 86_400_000;

    /// A strategy from a closure, so each test states its rule inline.
    struct FnStrategy<F> {
        lookback: usize,
        f: F,
    }

    impl<F> PortfolioStrategy for FnStrategy<F>
    where
        F: std::ops::Fn(&StrategyContext) -> Option<Vec<Target>> + Send + Sync,
    {
        fn id(&self) -> &'static str {
            "test"
        }
        fn lookback(&self) -> usize {
            self.lookback
        }
        fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
            (self.f)(ctx)
        }
    }

    fn strat<F>(f: F) -> FnStrategy<F>
    where
        F: std::ops::Fn(&StrategyContext) -> Option<Vec<Target>> + Send + Sync,
    {
        strat_lb(5, f)
    }

    fn strat_lb<F>(lookback: usize, f: F) -> FnStrategy<F>
    where
        F: std::ops::Fn(&StrategyContext) -> Option<Vec<Target>> + Send + Sync,
    {
        FnStrategy { lookback, f }
    }

    fn target(sym: &str, w: f64) -> Target {
        Target {
            symbol: Symbol::from(sym),
            weight: w,
            reason: format!("test {sym}"),
        }
    }

    /// `(open, close)` per day starting at day `first`.
    fn series(sym: &str, first: i64, oc: &[(f64, f64)]) -> Vec<Bar> {
        oc.iter()
            .enumerate()
            .map(|(i, &(open, close))| Bar {
                symbol: Symbol::from(sym),
                ts: (first + i as i64) * DAY,
                open,
                high: open.max(close),
                low: open.min(close),
                close,
                volume: 1.0,
            })
            .collect()
    }

    fn flat(sym: &str, first: i64, n: usize, p: f64) -> Vec<Bar> {
        series(sym, first, &vec![(p, p); n])
    }

    fn cfg() -> PortfolioConfig {
        PortfolioConfig {
            starting_cash: 100_000.0,
            fee_bps: 0.0,
            slippage_bps: 0.0,
            max_gross: 1.0,
            allow_short: false,
            min_trade_pct: 0.0,
            monthly_target: 0.10,
        }
    }

    fn map(series: Vec<Vec<Bar>>) -> HashMap<Symbol, Vec<Bar>> {
        series
            .into_iter()
            .map(|s| (s[0].symbol.clone(), s))
            .collect()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn equity_is_cash_plus_marked_positions_every_day() {
        let a: Vec<(f64, f64)> = (0..12)
            .map(|i| (100.0 + i as f64, 101.0 + i as f64))
            .collect();
        let b: Vec<(f64, f64)> = (0..12)
            .map(|i| (50.0 - i as f64, 49.5 - i as f64))
            .collect();
        let bars = map(vec![series("A", 0, &a), series("B", 0, &b)]);
        let s = strat(|ctx: &StrategyContext| {
            let w = if ctx.day_index.is_multiple_of(3) {
                0.7
            } else {
                0.2
            };
            Some(vec![target("A", w), target("B", 0.9 - w)])
        });
        let c = PortfolioConfig {
            fee_bps: 10.0,
            slippage_bps: 5.0,
            ..cfg()
        };
        let run = run_portfolio(&bars, &s, &c, Window::Days(12), None);
        assert_eq!(run.days.len(), 12);
        assert!(run.days.iter().any(|d| !d.fills.is_empty()));
        for (i, d) in run.days.iter().enumerate() {
            let marked: f64 = d.positions.iter().map(|p| p.qty * p.price).sum();
            assert!(close(d.equity, d.cash + marked), "day {i}");
            for p in &d.positions {
                let today = bars[&Symbol::from(p.symbol.as_str())][i].close;
                assert_eq!(p.price, today, "marked at today's close");
                assert!(close(p.value, p.qty * today));
            }
        }
    }

    #[test]
    fn long_round_trip_on_flat_prices_costs_exactly_the_fees() {
        let bars = map(vec![flat("A", 0, 6, 100.0)]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("A", 1.0)]),
            2 => Some(vec![]),
            _ => None,
        });
        let c = PortfolioConfig {
            fee_bps: 10.0,
            ..cfg()
        };
        let run = run_portfolio(&bars, &s, &c, Window::Days(6), None);
        // Buy 1,000 at day 1's open, sell 1,000 at day 3's open; 10 bps each side.
        let fees = 2.0 * 1_000.0 * 100.0 * 0.001;
        assert!(close(run.metrics.total_fees, fees));
        assert!(close(run.days.last().unwrap().equity, 100_000.0 - fees));
        assert_eq!(run.days[1].fills.len(), 1);
        assert_eq!(run.days[1].fills[0].decided_ts, 0, "decided on day 0");
        assert_eq!(run.days[3].fills[0].side, "Sell");
        assert_eq!(run.trades.len(), 1);
        assert_eq!(run.trades[0].side, "long");
        assert!(close(run.trades[0].pnl, -fees));
        assert_eq!(run.metrics.num_trades, 1);
        assert_eq!(run.metrics.profit_factor, Some(0.0));
        assert!(close(
            run.metrics.turnover * mean(run.days.iter().map(|d| d.equity)),
            200_000.0
        ));
    }

    #[test]
    fn short_round_trip_on_a_falling_price_makes_money() {
        // Opens differ from the previous close, so "filled at the next open" shows.
        let bars = map(vec![series(
            "A",
            0,
            &[
                (100.0, 100.0),
                (99.0, 95.0),
                (91.0, 90.0),
                (80.0, 80.0),
                (80.0, 80.0),
            ],
        )]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("A", -0.5)]),
            2 => Some(vec![]),
            _ => None,
        });
        let c = PortfolioConfig {
            fee_bps: 10.0,
            allow_short: true,
            ..cfg()
        };
        let run = run_portfolio(&bars, &s, &c, Window::Days(5), None);
        // Sized on day 0's close: −0.5 × 100,000 / 100 = −500 shares, filled at 99.
        let f = &run.days[1].fills[0];
        assert_eq!((f.side.as_str(), f.qty, f.price), ("Sell", 500.0, 99.0));
        assert!(run.days[1].positions[0].qty < 0.0);
        // Covered at day 3's open, 80. pnl = (99 − 80)·500 − fees on both legs.
        let fees = 500.0 * 99.0 * 0.001 + 500.0 * 80.0 * 0.001;
        let t = &run.trades[0];
        assert_eq!(t.side, "short");
        assert!(close(t.pnl, 19.0 * 500.0 - fees), "pnl={}", t.pnl);
        assert!(t.pnl > 0.0);
        assert!(close(run.days.last().unwrap().equity, 100_000.0 + t.pnl));
    }

    #[test]
    fn portfolio_never_looks_ahead() {
        let bars = map(vec![
            series(
                "A",
                0,
                &(0..30)
                    .map(|i| (i as f64 + 1.0, i as f64 + 1.5))
                    .collect::<Vec<_>>(),
            ),
            flat("B", 3, 27, 10.0),
        ]);
        let violations = Mutex::new(Vec::<String>::new());
        let seen_days = Mutex::new(0usize);
        let s = strat_lb(4, |ctx: &StrategyContext| {
            *seen_days.lock().unwrap() += 1;
            for (sym, slice) in ctx.bars.iter() {
                if slice.len() > 4 {
                    violations
                        .lock()
                        .unwrap()
                        .push(format!("{sym}: {} bars", slice.len()));
                }
                if let Some(b) = slice.iter().find(|b| b.ts > ctx.ts) {
                    violations
                        .lock()
                        .unwrap()
                        .push(format!("{sym}: bar {} > {}", b.ts, ctx.ts));
                }
                if slice.last().map(|b| b.ts) != Some(ctx.ts) {
                    violations
                        .lock()
                        .unwrap()
                        .push(format!("{sym}: stale at {}", ctx.ts));
                }
            }
            Some(vec![target("A", 0.5), target("B", 0.5)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(20), None);
        assert_eq!(*seen_days.lock().unwrap(), 20);
        assert_eq!(run.days.len(), 20);
        assert!(
            violations.lock().unwrap().is_empty(),
            "{:?}",
            violations.lock().unwrap()
        );
        // Every fill is at an open strictly after the decision.
        for d in &run.days {
            for f in &d.fills {
                assert!(f.decided_ts < d.ts);
            }
        }
    }

    #[test]
    fn gross_cap_scales_weights() {
        let bars = map(vec![flat("A", 0, 5, 100.0), flat("B", 0, 5, 50.0)]);
        let s = strat(|ctx: &StrategyContext| {
            (ctx.day_index == 0).then(|| vec![target("A", 0.8), target("B", 0.8)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(5), None);
        assert!(run.days[0]
            .notes
            .iter()
            .any(|n| n.contains("scaled by 0.625")));
        let d = &run.days[1];
        assert!(close(d.gross_exposure, 1.0), "gross={}", d.gross_exposure);
        for p in &d.positions {
            assert!(close(p.weight, 0.5), "{} weight={}", p.symbol, p.weight);
        }
    }

    #[test]
    fn shorts_are_clamped_when_off() {
        let bars = map(vec![flat("A", 0, 5, 100.0)]);
        let s = strat(|_: &StrategyContext| Some(vec![target("A", -0.5)]));
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(5), None);
        assert!(run
            .days
            .iter()
            .all(|d| d.fills.is_empty() && d.positions.is_empty()));
        assert!(run.days[0]
            .notes
            .iter()
            .any(|n| n.contains("short clamped")));
    }

    #[test]
    fn a_late_listing_appears_only_once_it_has_bars() {
        let bars = map(vec![flat("A", 0, 10, 100.0), flat("B", 5, 5, 20.0)]);
        let seen = Mutex::new(Vec::<(usize, bool)>::new());
        let s = strat(|ctx: &StrategyContext| {
            seen.lock()
                .unwrap()
                .push((ctx.day_index, ctx.bars.contains_key(&Symbol::from("B"))));
            let n = ctx.bars.len() as f64;
            Some(
                ctx.bars
                    .keys()
                    .map(|s| target(s.as_str(), 1.0 / n))
                    .collect(),
            )
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(10), None);
        for (day, has_b) in seen.lock().unwrap().iter() {
            assert_eq!(*has_b, *day >= 5, "day {day}");
        }
        assert!(run.skipped_symbols.is_empty());
        assert!(run.days[6].positions.iter().any(|p| p.symbol == "B"));
    }

    #[test]
    fn a_symbol_whose_data_ends_is_closed_with_a_note() {
        let bars = map(vec![flat("A", 0, 5, 100.0), flat("B", 0, 10, 20.0)]);
        let s = strat(|ctx: &StrategyContext| {
            (ctx.day_index == 0).then(|| vec![target("A", 0.5), target("B", 0.5)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(10), None);
        let last_a = &run.days[4];
        assert!(last_a
            .notes
            .iter()
            .any(|n| n == "A: data ends, closed at last close"));
        assert!(last_a
            .fills
            .iter()
            .any(|f| f.symbol == "A" && f.side == "Sell"));
        for d in &run.days[4..] {
            assert!(d.positions.iter().all(|p| p.symbol != "A"));
        }
        let a_trades: Vec<&Trade> = run.trades.iter().filter(|t| t.symbol == "A").collect();
        assert_eq!(a_trades.len(), 1);
        assert_eq!(a_trades[0].exit_reason, "data ends, closed at last close");
        // B was never at its last bar before the calendar ended: still held.
        assert!(run.days[9].positions.iter().any(|p| p.symbol == "B"));
    }

    #[test]
    fn min_trade_pct_suppresses_a_tiny_rebalance() {
        let bars = map(vec![flat("A", 0, 6, 100.0)]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("A", 0.5)]),
            2 => Some(vec![target("A", 0.502)]),
            _ => None,
        });
        let fills = |min: f64| {
            let c = PortfolioConfig {
                min_trade_pct: min,
                ..cfg()
            };
            run_portfolio(&bars, &s, &c, Window::Days(6), None)
                .days
                .iter()
                .map(|d| d.fills.len())
                .sum::<usize>()
        };
        assert_eq!(fills(0.005), 1, "0.2% of equity is below the 0.5% floor");
        assert_eq!(fills(0.0), 2);
    }

    #[test]
    fn last_day_orders_are_left_unfilled_with_a_note() {
        let bars = map(vec![flat("A", 0, 4, 100.0)]);
        let s = strat(|ctx: &StrategyContext| (ctx.day_index == 3).then(|| vec![target("A", 1.0)]));
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(4), None);
        assert!(run.days.iter().all(|d| d.fills.is_empty()));
        assert!(run.days[3]
            .notes
            .contains(&"1 orders not filled: run ended".to_string()));
    }

    #[test]
    fn a_symbol_without_a_bar_today_keeps_its_position_and_gets_a_note() {
        // B trades every day, A only on even days (a stock beside a 24/7 symbol).
        let a: Vec<Bar> = flat("A", 0, 10, 100.0)
            .into_iter()
            .filter(|b| (b.ts / DAY) % 2 == 0)
            .collect();
        let bars = map(vec![a, flat("B", 0, 10, 50.0)]);
        let s = strat(|ctx: &StrategyContext| {
            (ctx.day_index == 3).then(|| vec![target("A", 0.5), target("B", 0.5)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(10), None);
        assert!(run.days[3]
            .notes
            .contains(&"A: no bar today, skipped".to_string()));
        assert!(run.days[4].fills.iter().all(|f| f.symbol == "B"));
        assert_eq!(no_bar_notes(vec!["X".into(); 6]).len(), 1, "collapsed");
    }

    #[test]
    fn range_window_and_skipped_symbols() {
        let bars = map(vec![flat("A", 0, 10, 100.0), flat("Z", 0, 2, 5.0)]);
        let s = strat(|_: &StrategyContext| None);
        let run = run_portfolio(
            &bars,
            &s,
            &cfg(),
            Window::Range {
                start: 3 * DAY,
                end: 7 * DAY,
            },
            None,
        );
        assert_eq!(run.days.len(), 4);
        assert_eq!(run.window, (3 * DAY, 6 * DAY));
        assert_eq!(run.skipped_symbols, ["Z"]);
    }

    #[test]
    fn monthly_returns_match_hand_arithmetic() {
        // 2026-01-15 .. 2026-03-31, one day picked per month end plus a mid-month day.
        let ts = |y: i32, m: u32, d: u32| {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(5, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis()
        };
        let day = |t: i64, equity: f64, bench: f64| PortfolioDay {
            ts: t,
            equity,
            cash: equity,
            gross_exposure: 0.0,
            net_exposure: 0.0,
            positions: vec![],
            fills: vec![],
            notes: vec![],
            benchmark_equity: Some(bench),
        };
        let days = vec![
            day(ts(2026, 1, 15), 100_000.0, 100_000.0),
            day(ts(2026, 1, 30), 110_000.0, 102_000.0),
            day(ts(2026, 2, 10), 120_000.0, 90_000.0),
            day(ts(2026, 2, 27), 99_000.0, 96_900.0),
            day(ts(2026, 3, 31), 108_900.0, 96_900.0),
        ];
        let m = monthly_returns(&days, 100_000.0);
        let got: Vec<(&str, f64, f64)> = m
            .iter()
            .map(|r| (r.month.as_str(), r.ret, r.benchmark_ret.unwrap()))
            .collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].0, "2026-01");
        assert!(close(got[0].1, 0.10) && close(got[0].2, 0.02));
        assert_eq!(got[1].0, "2026-02");
        assert!(close(got[1].1, -0.10) && close(got[1].2, -0.05));
        assert_eq!(got[2].0, "2026-03");
        assert!(close(got[2].1, 0.10) && close(got[2].2, 0.0));

        let trades: Vec<Trade> = vec![];
        let s = summarize(&days, &trades, 0.0, 0.0, &cfg());
        assert!(close(s.best_month, 0.10) && close(s.worst_month, -0.10));
        assert_eq!(
            s.months_hitting_target, 2,
            "10% counts as hitting a 10% target"
        );
        assert!(close(s.total_return, 0.089));
        assert!(close(s.benchmark_return.unwrap(), -0.031));
    }

    #[test]
    fn equal_weight_buy_and_hold_matches_the_hand_number() {
        // A: 100 → 130, B: 50 → 40; 50/50 at day 1's open, then held.
        let a = [
            (100.0, 100.0),
            (100.0, 110.0),
            (110.0, 120.0),
            (125.0, 130.0),
        ];
        let b = [(50.0, 50.0), (50.0, 45.0), (45.0, 42.0), (41.0, 40.0)];
        let bars = map(vec![series("A", 0, &a), series("B", 0, &b)]);
        let spy = flat("SPY", 0, 2, 200.0)
            .into_iter()
            .chain(series("SPY", 2, &[(210.0, 210.0), (220.0, 220.0)]))
            .collect::<Vec<_>>();
        let s = strat(|ctx: &StrategyContext| {
            (ctx.day_index == 0).then(|| vec![target("A", 0.5), target("B", 0.5)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(4), Some(&spy));
        // 500 A + 1,000 B → 500·130 + 1,000·40 = 105,000.
        assert!(close(run.days[3].equity, 105_000.0));
        assert!(close(run.metrics.total_return, 0.05));
        assert!(close(run.metrics.benchmark_return.unwrap(), 0.10));
        assert_eq!(run.days[0].benchmark_equity, Some(100_000.0));
        let pa = run.days[3]
            .positions
            .iter()
            .find(|p| p.symbol == "A")
            .unwrap();
        assert_eq!((pa.qty, pa.avg_cost), (500.0, 100.0));
        assert!(close(pa.unrealized_pnl, 15_000.0));
        // cagr over 3 sessions: 1.05^(252/3) − 1
        assert!(close(run.metrics.cagr, 1.05f64.powf(84.0) - 1.0));
        assert_eq!(run.metrics.num_trades, 0, "nothing closed");
        assert_eq!(run.trades.len(), 2, "two open lots listed");
    }
}
