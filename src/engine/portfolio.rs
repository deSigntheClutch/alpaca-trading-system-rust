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
//!
//! **Weekly trade cap** (`max_trades_per_week`, #119). One fill is one operation, and
//! it counts toward the ISO week (UTC date) of the day it executes, forced data-end
//! closes included. At a decision the budget is the cap minus the fills already in
//! the next session's ISO week minus the orders still waiting from earlier days.
//! Orders are ranked full exits first (so a cap never traps a position the strategy
//! wants out of), then in the order the strategy listed its targets; the first
//! `budget` are queued and the rest dropped with one note. At the fill the same
//! priority applies, and an order that would take the week over the cap is dropped.
//! A forced close always executes, even over the cap, and says so.

use std::collections::HashMap;

use chrono::Datelike;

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
/// A resize (not a close) smaller than this fraction of equity is f64 noise, e.g.
/// re-targeting a holding at its own qty·close/equity, which is off by about
/// qty·1e-16 shares: more than `QTY_EPS` on a book of 1e8+ shares. Applies even when
/// `min_trade_pct` is 0, so noise never becomes a fill or uses a weekly-cap slot.
const WEIGHT_EPS: f64 = 1e-9;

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
    /// At most this many fills per ISO week; `None` = no cap. See the module doc.
    pub max_trades_per_week: Option<u32>,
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
    /// Closes a held position (target weight 0): filled before everything else.
    exit: bool,
    /// Queue position across the whole run, so fills keep the decision's priority.
    seq: u64,
}

/// An order sized at a decision, before the weekly cap decides whether it is queued.
struct Candidate {
    book: usize,
    qty: f64,
    exit: bool,
    reason: String,
    /// "SYM: 12.0% → 20.0% — reason", written only if the order is queued.
    note: String,
}

/// `(ISO week-year, ISO week)` of a session's UTC date. The week-year, not the
/// calendar year: 2024-12-30 is in week 1 of 2025.
fn iso_week(ts: i64) -> (i32, u32) {
    chrono::DateTime::from_timestamp_millis(ts)
        .map(|d| {
            let w = d.date_naive().iso_week();
            (w.year(), w.week())
        })
        .unwrap_or((0, 0))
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
    // Fills per ISO week, for the weekly cap; `next_seq` orders the pending queue.
    let mut week_fills: HashMap<(i32, u32), u32> = HashMap::new();
    let mut next_seq: u64 = 0;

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

        let week = iso_week(t);

        // 1. Yesterday's (or an earlier day's) orders fill at today's open: full exits
        //    first, then in the order they were queued.
        let mut due: Vec<(bool, u64, usize)> = books
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.pending.as_ref().map(|p| (!p.exit, p.seq, i)))
            .collect();
        due.sort_unstable();
        for (_, _, i) in due {
            let b = &mut books[i];
            let Some(p) = b.pending.take() else { continue };
            if b.has_bar(t) {
                if let Some(cap) = cfg.max_trades_per_week {
                    if week_fills.get(&week).copied().unwrap_or(0) >= cap {
                        notes.push(format!(
                            "weekly trade cap {cap} reached: {} order dropped",
                            b.symbol
                        ));
                        continue;
                    }
                }
                *week_fills.entry(week).or_default() += 1;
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
                    notes.push(format!("{}: data ends, closed at last close", b.symbol));
                    let n = week_fills.entry(week).or_default();
                    *n += 1;
                    if let Some(cap) = cfg.max_trades_per_week.filter(|c| *n > *c) {
                        notes.push(format!(
                            "weekly trade cap {cap} exceeded by a forced close ({})",
                            b.symbol
                        ));
                    }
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
            max_gross: cfg.max_gross,
        };

        // 5. Targets → orders for the next open.
        if let Some(book) = strategy.targets(&ctx) {
            let want = shape_book(book, &books, &index, cfg, &mut notes);
            if equity <= 0.0 {
                notes.push("equity is not positive: no new orders".to_string());
            } else {
                let mut no_bar: Vec<String> = Vec::new();
                // Held names the book keeps that need no order: "SYM — reason".
                let mut held: Vec<String> = Vec::new();
                let mut orders: Vec<Candidate> = Vec::new();
                for (i, w, reason) in want {
                    let b = &books[i];
                    if !b.has_bar(t) {
                        if w != 0.0 && b.held() {
                            // Kept, just not tradable today: no line of its own.
                            held.push(format!("{} — {}", b.symbol, reason));
                        } else if w != 0.0 || b.held() {
                            no_bar.push(b.symbol.to_string());
                        }
                        continue;
                    }
                    let close = b.last_close;
                    let delta = if close > 0.0 {
                        w * equity / close - b.qty
                    } else {
                        0.0
                    };
                    let closing = w == 0.0;
                    let floor = cfg.min_trade_pct.max(WEIGHT_EPS);
                    let too_small = delta.abs() <= QTY_EPS
                        || (!closing && (delta * close).abs() < floor * equity);
                    if too_small {
                        if w != 0.0 && b.held() {
                            held.push(format!("{} — {}", b.symbol, reason));
                        }
                        continue;
                    }
                    orders.push(Candidate {
                        book: i,
                        qty: delta,
                        exit: closing && b.held(),
                        note: format!(
                            "{}: {:.1}% → {:.1}% — {}",
                            b.symbol,
                            b.qty * close / equity * 100.0,
                            w * 100.0,
                            reason
                        ),
                        reason,
                    });
                }
                // Full exits first, then the strategy's own order (the sort is stable).
                orders.sort_by_key(|o| !o.exit);
                let budget = match (cfg.max_trades_per_week, decision_days.get(day_index + 1)) {
                    (Some(cap), Some(&next)) => {
                        let used = week_fills.get(&iso_week(next)).copied().unwrap_or(0);
                        let waiting = books.iter().filter(|b| b.pending.is_some()).count();
                        (cap.saturating_sub(used) as usize).saturating_sub(waiting)
                    }
                    // No cap, or no next session: these orders never fill anyway.
                    _ => orders.len(),
                };
                let dropped: Vec<Candidate> = orders.split_off(budget.min(orders.len()));
                for o in orders {
                    notes.push(o.note);
                    books[o.book].pending = Some(Pending {
                        qty: o.qty,
                        reason: o.reason,
                        decided_ts: t,
                        exit: o.exit,
                        seq: next_seq,
                    });
                    next_seq += 1;
                }
                if let (Some(cap), false) = (cfg.max_trades_per_week, dropped.is_empty()) {
                    let names: Vec<String> = dropped
                        .iter()
                        .map(|o| books[o.book].symbol.to_string())
                        .collect();
                    notes.push(format!(
                        "weekly trade cap {cap}: {} orders dropped ({})",
                        dropped.len(),
                        names.join(", ")
                    ));
                }
                notes.extend(held_note(held));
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
    sort_trades(&mut trades);

    let metrics = summarize(&days, &trades, total_fees, traded_notional, cfg);
    PortfolioRun {
        days,
        trades,
        metrics,
        window: (first_day, last_day),
        skipped_symbols,
    }
}

/// Entry day, then symbol, then exit day (open lots last).
fn sort_trades(trades: &mut [Trade]) {
    trades.sort_by(|a, b| {
        (a.entry_ts, &a.symbol, a.exit_ts.unwrap_or(i64::MAX)).cmp(&(
            b.entry_ts,
            &b.symbol,
            b.exit_ts.unwrap_or(i64::MAX),
        ))
    });
}

/// One account made of K independent sleeves (#121): sleeve i runs `strategies[i]`
/// through a plain `run_portfolio` with `starting_cash / K` and the rest of `cfg`
/// unchanged, so `max_trades_per_week` applies inside each sleeve. The result is the
/// merged account:
///
/// - days are zipped by index (the sleeves share the calendar); equity, cash and the
///   benchmark are sums; positions are merged by symbol (qty, value and unrealized
///   P&L summed, `avg_cost` the qty-weighted mean, weight and exposures recomputed
///   on the merged equity);
/// - fills and notes are concatenated in sleeve order, each prefixed `S{i}: `
///   (i from 1); trades are concatenated and sorted as `run_portfolio` sorts them;
/// - metrics come from the same `summarize` over the merged days and trades, with
///   fees and traded notional summed, so they describe the merged account (its
///   drawdown is the drawdown of the summed curve, not a mean of the sleeves').
///
/// With one strategy this is `run_portfolio` untouched: no prefix, no merge.
pub fn run_portfolio_sleeves(
    bars: &HashMap<Symbol, Vec<Bar>>,
    strategies: &[&dyn PortfolioStrategy],
    cfg: &PortfolioConfig,
    window: Window,
    benchmark: Option<&[Bar]>,
) -> PortfolioRun {
    assert!(!strategies.is_empty(), "at least one sleeve");
    if let [only] = strategies {
        return run_portfolio(bars, *only, cfg, window, benchmark);
    }
    let sleeve_cfg = PortfolioConfig {
        starting_cash: cfg.starting_cash / strategies.len() as f64,
        ..cfg.clone()
    };
    let runs: Vec<PortfolioRun> = strategies
        .iter()
        .map(|s| run_portfolio(bars, *s, &sleeve_cfg, window, benchmark))
        .collect();

    let n = runs[0].days.len();
    let mut days: Vec<PortfolioDay> = Vec::with_capacity(n);
    for d in 0..n {
        let ts = runs[0].days[d].ts;
        let mut cash = 0.0;
        let mut equity = 0.0;
        let mut benchmark_equity = Some(0.0);
        let mut fills = Vec::new();
        let mut notes = Vec::new();
        let mut merged: Vec<PositionSnap> = Vec::new();
        for (i, run) in runs.iter().enumerate() {
            assert_eq!(run.days.len(), n, "sleeves share the calendar");
            let day = &run.days[d];
            assert_eq!(day.ts, ts, "sleeves share the calendar");
            cash += day.cash;
            equity += day.equity;
            benchmark_equity = benchmark_equity
                .zip(day.benchmark_equity)
                .map(|(a, b)| a + b);
            let tag = format!("S{}: ", i + 1);
            fills.extend(day.fills.iter().map(|f| FillRecord {
                reason: format!("{tag}{}", f.reason),
                ..f.clone()
            }));
            notes.extend(day.notes.iter().map(|x| format!("{tag}{x}")));
            // Summed as they come; `avg_cost` holds Σ qty·avg_cost until the end.
            for p in &day.positions {
                match merged.iter_mut().find(|m| m.symbol == p.symbol) {
                    Some(m) => {
                        m.qty += p.qty;
                        m.value += p.value;
                        m.unrealized_pnl += p.unrealized_pnl;
                        m.avg_cost += p.qty * p.avg_cost;
                    }
                    None => merged.push(PositionSnap {
                        avg_cost: p.qty * p.avg_cost,
                        ..p.clone()
                    }),
                }
            }
        }
        // record_day lists positions in book order, which is symbol order.
        merged.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        let frac = |v: f64| if equity > 0.0 { v / equity } else { 0.0 };
        let (mut gross, mut net) = (0.0, 0.0);
        for m in merged.iter_mut() {
            gross += m.value.abs();
            net += m.value;
            m.weight = frac(m.value);
            m.avg_cost = if m.qty != 0.0 {
                m.avg_cost / m.qty
            } else {
                0.0
            };
        }
        let positions = merged;
        days.push(PortfolioDay {
            ts,
            equity,
            cash,
            gross_exposure: frac(gross),
            net_exposure: frac(net),
            positions,
            fills,
            notes,
            benchmark_equity,
        });
    }

    let total_fees: f64 = runs.iter().map(|r| r.metrics.total_fees).sum();
    let traded_notional: f64 = runs
        .iter()
        .map(|r| {
            r.days
                .iter()
                .flat_map(|d| &d.fills)
                .map(|f| f.notional)
                .sum::<f64>()
        })
        .sum();
    let window = runs[0].window;
    let skipped_symbols = runs[0].skipped_symbols.clone();
    let mut trades: Vec<Trade> = runs.into_iter().flat_map(|r| r.trades).collect();
    sort_trades(&mut trades);
    let metrics = summarize(&days, &trades, total_fees, traded_notional, cfg);
    PortfolioRun {
        days,
        trades,
        metrics,
        window,
        skipped_symbols,
    }
}

/// Turn the strategy's raw book into `(book index, weight, reason)` rows, in the
/// order the strategy listed them (the weekly cap queues orders in that order): last
/// entry per symbol wins, unknown symbols and non-finite weights are dropped, shorts
/// clamped when they are off, the whole book scaled down to `max_gross`, and every
/// held symbol the book left out appended at weight 0. Every adjustment leaves a note.
fn shape_book(
    book: Vec<crate::traits::Target>,
    books: &[Book],
    index: &HashMap<Symbol, usize>,
    cfg: &PortfolioConfig,
    notes: &mut Vec<String>,
) -> Vec<(usize, f64, String)> {
    let mut want: Vec<(usize, f64, String)> = Vec::new();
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
        // A repeated symbol: the later entry wins and takes the later place.
        want.retain(|(j, _, _)| *j != i);
        want.push((i, w, target.reason));
    }

    let gross: f64 = want.iter().map(|(_, w, _)| w.abs()).sum();
    if gross > cfg.max_gross + 1e-12 && gross > 0.0 {
        let scale = cfg.max_gross / gross;
        notes.push(format!(
            "gross {:.1}% above the {:.1}% cap: weights scaled by {:.3}",
            gross * 100.0,
            cfg.max_gross * 100.0,
            scale
        ));
        for (_, w, _) in want.iter_mut() {
            *w *= scale;
        }
    }

    for (i, b) in books.iter().enumerate() {
        if b.held() && !want.iter().any(|(j, _, _)| *j == i) {
            want.push((i, 0.0, "not in the target book".to_string()));
        }
    }
    want
}

/// Held names the new book keeps without an order, folded into one line so a quiet
/// rebalance is one note, not one per position.
fn held_note(held: Vec<String>) -> Option<String> {
    const MAX_NAMED: usize = 10;
    match held.len() {
        0 => None,
        n if n <= MAX_NAMED => Some(format!("held: {}", held.join("; "))),
        n => Some(format!("held: {n} positions unchanged")),
    }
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
            max_trades_in_week: 0,
            fills: 0,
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
        max_trades_in_week: max_fills_in_a_week(days),
        fills: days.iter().map(|d| d.fills.len() as u32).sum(),
    }
}

/// Fills in the busiest ISO week of the recorded days; 0 when nothing filled.
fn max_fills_in_a_week(days: &[PortfolioDay]) -> u32 {
    let mut per_week: HashMap<(i32, u32), u32> = HashMap::new();
    for d in days {
        *per_week.entry(iso_week(d.ts)).or_default() += d.fills.len() as u32;
    }
    per_week.into_values().max().unwrap_or(0)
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
    use chrono::Datelike;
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
            max_trades_per_week: None,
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

    /// Epoch millis of a UTC date at 05:00 (a daily bar's usual stamp).
    fn date(y: i32, m: u32, d: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(5, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    /// Mon–Fri sessions from `first` (inclusive).
    fn weekdays(first: (i32, u32, u32), n: usize) -> Vec<i64> {
        chrono::NaiveDate::from_ymd_opt(first.0, first.1, first.2)
            .unwrap()
            .iter_days()
            .filter(|d| d.weekday().num_days_from_monday() < 5)
            .take(n)
            .map(|d| d.and_hms_opt(5, 0, 0).unwrap().and_utc().timestamp_millis())
            .collect()
    }

    fn flat_on(sym: &str, days: &[i64], p: f64) -> Vec<Bar> {
        days.iter()
            .map(|&ts| Bar {
                symbol: Symbol::from(sym),
                ts,
                open: p,
                high: p,
                low: p,
                close: p,
                volume: 1.0,
            })
            .collect()
    }

    fn capped(n: u32) -> PortfolioConfig {
        PortfolioConfig {
            max_trades_per_week: Some(n),
            ..cfg()
        }
    }

    #[test]
    fn weekly_cap_keeps_the_exits_and_the_strategys_first_picks() {
        // Monday 2024-01-01 buys A0..A9; Monday 2024-01-08 wants 30 orders: 5 exits
        // (listed last) and 25 buys listed in reverse name order.
        let days = weekdays((2024, 1, 1), 15);
        let mut all = Vec::new();
        let a: Vec<String> = (0..10).map(|i| format!("A{i}")).collect();
        let b: Vec<String> = (0..25).rev().map(|i| format!("B{i:02}")).collect();
        for s in a.iter().chain(&b) {
            all.push(flat_on(s, &days, 100.0));
        }
        let bars = map(all);
        let monday2 = days[5];
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(a.iter().map(|s| target(s, 0.05)).collect()),
            5 => Some(
                b.iter()
                    .map(|s| target(s, 0.02))
                    .chain(a[5..].iter().map(|s| target(s, 0.05)))
                    .chain(a[..5].iter().map(|s| target(s, 0.0)))
                    .collect(),
            ),
            _ => None,
        });
        let run = run_portfolio(&bars, &s, &capped(10), Window::Days(15), None);

        assert_eq!(run.days[1].fills.len(), 10, "week 1: the ten buys");
        let tuesday2 = &run.days[6];
        let got: Vec<(&str, &str)> = tuesday2
            .fills
            .iter()
            .map(|f| (f.symbol.as_str(), f.side.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("A0", "Sell"),
                ("A1", "Sell"),
                ("A2", "Sell"),
                ("A3", "Sell"),
                ("A4", "Sell"),
                ("B24", "Buy"),
                ("B23", "Buy"),
                ("B22", "Buy"),
                ("B21", "Buy"),
                ("B20", "Buy"),
            ],
            "exits first, then the strategy's order, not the names'"
        );
        assert!(tuesday2.fills.iter().all(|f| f.decided_ts == monday2));
        let notes = &run.days[5].notes;
        let dropped = notes
            .iter()
            .find(|n| n.starts_with("weekly trade cap 10: 20 orders dropped (B19, B18,"))
            .unwrap_or_else(|| panic!("{notes:?}"));
        assert!(dropped.ends_with("B01, B00)"));
        assert_eq!(
            notes
                .iter()
                .filter(|n| n.contains("weekly trade cap"))
                .count(),
            1,
            "one note for the lot"
        );
        assert!(notes.contains(&"A0: 5.0% → 0.0% — test A0".to_string()));
        assert!(notes.contains(&"B24: 0.0% → 2.0% — test B24".to_string()));
        assert!(
            !notes.iter().any(|n| n.starts_with("B19:")),
            "dropped: no line"
        );
        assert!(notes.contains(
            &"held: A5 — test A5; A6 — test A6; A7 — test A7; A8 — test A8; A9 — test A9"
                .to_string()
        ));
        assert_eq!(run.metrics.max_trades_in_week, 10);
        assert_eq!(run.days.iter().map(|d| d.fills.len()).sum::<usize>(), 20);
    }

    #[test]
    fn iso_weeks_straddle_the_year_boundary() {
        assert_eq!(iso_week(date(2024, 12, 27)), (2024, 52));
        assert_eq!(
            iso_week(date(2024, 12, 30)),
            (2025, 1),
            "week-year, not year"
        );
        assert_eq!(iso_week(date(2025, 1, 3)), (2025, 1));
        assert_eq!(iso_week(date(2025, 1, 6)), (2025, 2));

        // An order every day (the weight moves 1 point a day), cap 2 a week: each
        // ISO week gets two fills and then nothing. Monday 2024-12-30 to Friday
        // 2025-01-03 is one ISO week; keyed by calendar year, 2025-01-01 would open a
        // fresh budget and fill.
        let days = weekdays((2024, 12, 23), 15);
        let bars = map(vec![flat_on("A", &days, 100.0)]);
        let s = strat(|ctx: &StrategyContext| {
            Some(vec![target("A", 0.3 + 0.01 * ctx.day_index as f64)])
        });
        let run = run_portfolio(&bars, &s, &capped(2), Window::Days(15), None);
        let filled: Vec<i64> = run
            .days
            .iter()
            .filter(|d| !d.fills.is_empty())
            .map(|d| d.ts)
            .collect();
        assert_eq!(
            filled,
            [
                date(2024, 12, 24),
                date(2024, 12, 25),
                date(2024, 12, 30),
                date(2024, 12, 31),
                date(2025, 1, 6),
                date(2025, 1, 7),
            ]
        );
        assert_eq!(run.metrics.max_trades_in_week, 2);
    }

    #[test]
    fn a_waiting_order_is_dropped_at_the_fill_and_a_forced_close_goes_over() {
        // Week 1 (2024-01-01..05), week 2 (01-08..12). D trades every day.
        let days = weekdays((2024, 1, 1), 10);
        let d = flat_on("D", &days, 10.0);
        // C ends on Monday of week 2: closed at that close (a forced fill).
        let c = flat_on("C", &days[..6], 50.0);
        // B has no bar on Monday of week 2.
        let b_days: Vec<i64> = days.iter().copied().filter(|&t| t != days[5]).collect();
        let b = flat_on("B", &b_days, 20.0);
        let bars = map(vec![b, c, d]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("C", 0.3)]),
            4 => Some(vec![target("C", 0.3), target("B", 0.3)]),
            _ => None,
        });
        // Cap 1: C fills Tuesday of week 1. Friday's B order is queued for Monday
        // (week 2, empty), waits for B's bar, and by Tuesday C's forced close has
        // used week 2's one trade.
        let run = run_portfolio(&bars, &s, &capped(1), Window::Days(10), None);
        assert_eq!(run.days[1].fills.len(), 1);
        assert!(run.days[4]
            .notes
            .iter()
            .any(|n| n.starts_with("B: 0.0% → 30.0%")));
        assert!(run.days[5].fills.iter().any(|f| f.symbol == "C"));
        assert!(!run.days[5].notes.iter().any(|n| n.contains("exceeded")));
        assert!(run.days[6].fills.is_empty());
        assert!(
            run.days[6]
                .notes
                .contains(&"weekly trade cap 1 reached: B order dropped".to_string()),
            "{:?}",
            run.days[6].notes
        );

        // Cap 1 again, but B buys on Monday of week 2 and fills Tuesday; C's data
        // ends Wednesday, and its forced close takes the week to 2.
        let c = flat_on("C", &days[..8], 50.0);
        let bars = map(vec![
            flat_on("B", &days, 20.0),
            c,
            flat_on("D", &days, 10.0),
        ]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("C", 0.3)]),
            5 => Some(vec![target("C", 0.3), target("B", 0.3)]),
            _ => None,
        });
        let run = run_portfolio(&bars, &s, &capped(1), Window::Days(10), None);
        assert!(run.days[6].fills.iter().any(|f| f.symbol == "B"));
        assert!(run.days[7].fills.iter().any(|f| f.symbol == "C"));
        assert!(run.days[7]
            .notes
            .contains(&"weekly trade cap 1 exceeded by a forced close (C)".to_string()));
        assert_eq!(run.metrics.max_trades_in_week, 2, "forced closes count");
    }

    #[test]
    fn no_cap_is_the_uncapped_run() {
        // The busy two-symbol book of the equity test: no cap and a cap that never
        // binds give the same fills, the same equity and no cap notes.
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
        let none = run_portfolio(&bars, &s, &cfg(), Window::Days(12), None);
        let big = run_portfolio(&bars, &s, &capped(1000), Window::Days(12), None);
        for (x, y) in none.days.iter().zip(&big.days) {
            assert_eq!(x.fills, y.fills);
            assert_eq!(x.equity, y.equity);
            assert!(!x.notes.iter().any(|n| n.contains("weekly trade cap")));
        }
        assert!(none.metrics.max_trades_in_week >= 2);
        assert_eq!(
            none.metrics.max_trades_in_week,
            big.metrics.max_trades_in_week
        );
    }

    #[test]
    fn notes_show_the_actual_weight_and_fold_what_did_not_change() {
        let bars = map(vec![flat("A", 0, 8, 100.0), flat("B", 0, 8, 50.0)]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("A", 0.5), target("B", 0.25)]),
            2 => Some(vec![target("A", 0.5), target("B", 0.25)]),
            4 => Some(vec![target("A", 0.3), target("B", 0.25)]),
            _ => None,
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(8), None);
        assert_eq!(
            run.days[0].notes,
            ["A: 0.0% → 50.0% — test A", "B: 0.0% → 25.0% — test B"]
        );
        assert_eq!(run.days[2].notes, ["held: A — test A; B — test B"]);
        assert_eq!(
            run.days[4].notes,
            ["A: 50.0% → 30.0% — test A", "held: B — test B"]
        );
        assert_eq!(
            held_note(vec!["X — r".into(); 11]).unwrap(),
            "held: 11 positions unchanged"
        );
        assert_eq!(held_note(vec![]), None);
    }

    #[test]
    fn the_from_weight_is_the_drifted_weight_not_the_last_target() {
        // A doubles on day 3; B is flat. Day 4: A = 100k of 150k equity.
        let a = [
            (100.0, 100.0),
            (100.0, 100.0),
            (100.0, 100.0),
            (200.0, 200.0),
            (200.0, 200.0),
            (200.0, 200.0),
        ];
        let bars = map(vec![series("A", 0, &a), flat("B", 0, 6, 50.0)]);
        let s = strat(|ctx: &StrategyContext| {
            matches!(ctx.day_index, 0 | 4).then(|| vec![target("A", 0.5), target("B", 0.25)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(6), None);
        assert_eq!(
            run.days[4].notes,
            ["A: 66.7% → 50.0% — test A", "B: 16.7% → 25.0% — test B"]
        );
    }

    #[test]
    fn a_held_name_without_a_bar_today_is_folded_into_held() {
        // A trades on even days only; day 3 is a decision on which A has no bar.
        let a: Vec<Bar> = flat("A", 0, 10, 100.0)
            .into_iter()
            .filter(|b| (b.ts / DAY) % 2 == 0)
            .collect();
        let bars = map(vec![a, flat("B", 0, 10, 50.0)]);
        let s = strat(|ctx: &StrategyContext| {
            matches!(ctx.day_index, 0 | 3).then(|| vec![target("A", 0.5), target("B", 0.4)])
        });
        let run = run_portfolio(&bars, &s, &cfg(), Window::Days(10), None);
        assert!(
            run.days[2].fills.iter().any(|f| f.symbol == "A"),
            "A held by day 3"
        );
        assert_eq!(run.days[3].notes, ["held: A — test A; B — test B"]);
    }

    #[test]
    fn keeping_the_current_weight_trades_nothing_even_with_no_trade_floor() {
        // The strategy re-targets each holding at qty·close/equity, as momentum_rotation
        // does for a kept name. The order is 0 shares in exact arithmetic and about
        // qty·1e-16 in f64: more than QTY_EPS once a book holds 1e8+ shares.
        let n = 30;
        let up = |p0: f64, g: f64| -> Vec<(f64, f64)> {
            (0..n)
                .map(|i| {
                    let c = p0 * g.powi(i as i32);
                    (c / g, c)
                })
                .collect()
        };
        let bars = map(vec![
            series("A", 0, &up(1.0, 1.003)),
            series("B", 0, &up(7.0, 1.002)),
        ]);
        let s = strat(|ctx: &StrategyContext| {
            if ctx.day_index == 0 {
                return Some(vec![target("A", 0.45), target("B", 0.45)]);
            }
            Some(
                ctx.positions
                    .iter()
                    .map(|(sym, q)| Target {
                        symbol: sym.clone(),
                        weight: q * ctx.bars[sym].last().unwrap().close / ctx.equity,
                        reason: "keep".into(),
                    })
                    .collect(),
            )
        });
        let c = PortfolioConfig {
            starting_cash: 1e9,
            fee_bps: 1.0,
            slippage_bps: 5.0,
            ..cfg() // min_trade_pct 0
        };
        let run = run_portfolio(&bars, &s, &c, Window::Days(n), None);
        assert_eq!(run.days[1].fills.len(), 2);
        let later: Vec<&FillRecord> = run.days[2..].iter().flat_map(|d| &d.fills).collect();
        assert!(
            later.is_empty(),
            "{} noise fills: {:?}",
            later.len(),
            later.first()
        );
    }

    #[test]
    fn weekly_cap_counts_waiting_orders_and_fills_exits_before_them() {
        // Week 1 = days 0..4 (2024-01-01..05), week 2 starts day 5. B has no bar on
        // day 5, so Friday's B buy is still waiting when Monday decides.
        let days = weekdays((2024, 1, 1), 8);
        let b_days: Vec<i64> = days.iter().copied().filter(|&t| t != days[5]).collect();
        let bars = map(vec![
            flat_on("B", &b_days, 20.0),
            flat_on("C", &days, 30.0),
            flat_on("D", &days, 40.0),
            flat_on("X", &days, 10.0),
        ]);
        let s = strat(|ctx: &StrategyContext| match ctx.day_index {
            0 => Some(vec![target("X", 0.2)]),
            4 => Some(vec![target("X", 0.2), target("B", 0.2)]),
            5 => Some(vec![
                target("X", 0.0),
                target("C", 0.2),
                target("D", 0.2),
                target("B", 0.2),
            ]),
            _ => None,
        });
        let run = run_portfolio(&bars, &s, &capped(2), Window::Days(8), None);
        // Monday: cap 2, nothing filled yet in week 2, B waiting → room for one order.
        let monday = &run.days[5].notes;
        assert!(
            monday.contains(&"weekly trade cap 2: 2 orders dropped (C, D)".to_string()),
            "{monday:?}"
        );
        assert!(monday.contains(&"X: 20.0% → 0.0% — test X".to_string()));
        // Tuesday: Monday's exit fills before Friday's waiting buy.
        let got: Vec<(&str, &str)> = run.days[6]
            .fills
            .iter()
            .map(|f| (f.symbol.as_str(), f.side.as_str()))
            .collect();
        assert_eq!(got, [("X", "Sell"), ("B", "Buy")]);
        assert!(!run.days[6]
            .notes
            .iter()
            .any(|n| n.contains("weekly trade cap")));
    }

    // ---- sleeves ------------------------------------------------------------------

    /// A rises then falls; B is flat then drops: sleeve 1 (all in A from day 0) and
    /// sleeve 2 (half A, half B from day 2) draw down at different times.
    fn two_sleeve_bars() -> HashMap<Symbol, Vec<Bar>> {
        let a = [
            100.0, 100.0, 110.0, 120.0, 90.0, 90.0, 100.0, 100.0, 105.0, 105.0,
        ];
        let b = [
            100.0, 100.0, 100.0, 100.0, 100.0, 100.0, 80.0, 80.0, 82.0, 82.0,
        ];
        let oc = |cs: &[f64]| cs.iter().map(|&c| (c, c)).collect::<Vec<_>>();
        map(vec![series("A", 0, &oc(&a)), series("B", 0, &oc(&b))])
    }

    #[test]
    fn sleeves_merge_by_symbol_and_measure_the_merged_curve() {
        let bars = two_sleeve_bars();
        let s1 =
            strat(|ctx: &StrategyContext| (ctx.day_index == 0).then(|| vec![target("A", 1.0)]));
        let s2 = strat(|ctx: &StrategyContext| {
            (ctx.day_index == 2).then(|| vec![target("A", 0.5), target("B", 0.5)])
        });
        let c = PortfolioConfig {
            fee_bps: 10.0,
            ..cfg()
        };
        let merged = run_portfolio_sleeves(&bars, &[&s1, &s2], &c, Window::Days(10), None);
        let half = PortfolioConfig {
            starting_cash: 50_000.0,
            ..c.clone()
        };
        let r1 = run_portfolio(&bars, &s1, &half, Window::Days(10), None);
        let r2 = run_portfolio(&bars, &s2, &half, Window::Days(10), None);

        assert_eq!(merged.days.len(), 10);
        for (i, d) in merged.days.iter().enumerate() {
            let (x, y) = (&r1.days[i], &r2.days[i]);
            assert_eq!(d.ts, x.ts);
            assert_eq!(d.equity, x.equity + y.equity, "day {i}");
            assert_eq!(d.cash, x.cash + y.cash, "day {i}");
            let marked: f64 = d.positions.iter().map(|p| p.qty * p.price).sum();
            assert!(close(d.equity, d.cash + marked), "day {i}");
            let gross: f64 = d.positions.iter().map(|p| p.value.abs()).sum();
            assert!(close(d.gross_exposure, gross / d.equity), "day {i}");
            let w: f64 = d.positions.iter().map(|p| p.weight).sum();
            assert!(close(d.net_exposure, w), "day {i}");
        }
        // From day 3 both sleeves hold A: one merged row. Sleeve 1 bought 500 at
        // 100; sleeve 2 sized 25,000 / 110 shares on day 2's close and paid 120
        // (avg_cost is the entry price, fees excluded).
        let d = &merged.days[3];
        assert_eq!(
            d.positions
                .iter()
                .map(|p| p.symbol.as_str())
                .collect::<Vec<_>>(),
            ["A", "B"]
        );
        let pa = &d.positions[0];
        let a1 = &r1.days[3].positions[0];
        let a2 = r2.days[3]
            .positions
            .iter()
            .find(|p| p.symbol == "A")
            .unwrap();
        assert!(close(pa.qty, a1.qty + a2.qty));
        assert!(close(pa.value, a1.value + a2.value));
        assert!(close(
            pa.unrealized_pnl,
            a1.unrealized_pnl + a2.unrealized_pnl
        ));
        assert!(close(
            pa.avg_cost,
            (a1.qty * a1.avg_cost + a2.qty * a2.avg_cost) / (a1.qty + a2.qty)
        ));
        assert!(
            close(pa.avg_cost, 106.25),
            "(500·100 + 227.27·120) / 727.27"
        );
        assert_eq!(pa.price, 120.0);
        assert!(close(pa.weight, pa.value / d.equity));

        // Fills: sleeve order, tagged.
        let tagged: Vec<String> = merged
            .days
            .iter()
            .flat_map(|d| d.fills.iter().map(|f| f.reason.clone()))
            .collect();
        assert_eq!(tagged, ["S1: test A", "S2: test A", "S2: test B"]);
        assert!(merged.days[2]
            .notes
            .contains(&"S2: A: 0.0% → 50.0% — test A".to_string()));
        assert_eq!(merged.metrics.fills, 3);
        assert_eq!(r1.metrics.fills + r2.metrics.fills, 3);

        // Metrics describe the summed curve.
        let curve: Vec<f64> = merged.days.iter().map(|d| d.equity).collect();
        let dd = metrics::max_drawdown(&curve);
        assert!(close(merged.metrics.max_drawdown, dd));
        let mean_dd = (r1.metrics.max_drawdown + r2.metrics.max_drawdown) / 2.0;
        assert!(
            (dd - mean_dd).abs() > 1e-3,
            "merged {dd} vs mean of sleeves {mean_dd}"
        );
        assert!(close(
            merged.metrics.total_return,
            curve.last().unwrap() / 100_000.0 - 1.0
        ));
        assert!(close(
            merged.metrics.total_fees,
            r1.metrics.total_fees + r2.metrics.total_fees
        ));
        let notional: f64 = merged
            .days
            .iter()
            .flat_map(|d| &d.fills)
            .map(|f| f.notional)
            .sum();
        assert!(close(
            merged.metrics.turnover,
            notional / mean(curve.iter().copied())
        ));
        assert_eq!(merged.metrics.max_trades_in_week, 3, "both sleeves' fills");
        assert_eq!(merged.trades.len(), r1.trades.len() + r2.trades.len());
        let mut want = r1.trades.clone();
        want.extend(r2.trades.clone());
        sort_trades(&mut want);
        assert_eq!(merged.trades, want);
    }

    #[test]
    fn one_sleeve_is_run_portfolio_untouched() {
        let bars = two_sleeve_bars();
        let s = strat(|ctx: &StrategyContext| {
            ctx.day_index
                .is_multiple_of(3)
                .then(|| vec![target("A", 0.6), target("B", 0.3)])
        });
        let one = run_portfolio_sleeves(&bars, &[&s], &cfg(), Window::Days(10), None);
        let plain = run_portfolio(&bars, &s, &cfg(), Window::Days(10), None);
        assert!(plain.metrics.fills > 0);
        assert_eq!(one.days, plain.days, "no S1 prefix, no merge");
        assert_eq!(one.trades, plain.trades);
        assert_eq!(one.metrics, plain.metrics);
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
