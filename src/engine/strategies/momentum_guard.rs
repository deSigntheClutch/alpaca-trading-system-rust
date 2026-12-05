//! `momentum_guard` (#121): `momentum_rotation` plus two guard signals and an optional
//! blended ranking.
//!
//! - **Ranking.** `blend = 1` ranks every eligible name separately on its 63-, 126-
//!   and 252-session return, then orders by the mean of the three ranks (one lucky
//!   horizon cannot carry a name). `blend = 0` is `momentum_rotation`'s single
//!   `lookback`-session momentum that skips the last `skip` sessions.
//! - **Market signal** (`regime_sma`): SPY's close below its own `regime_sma`-day
//!   average sells everything and buys nothing, exactly as `momentum_rotation`'s
//!   regime filter.
//! - **Stock signal** (`trend_sma`): a name whose close is below its own
//!   `trend_sma`-day average is sold if held and not bought.
//! - **Signal-check days** (`risk_days`): between rebalances the two signals are
//!   checked every `risk_days` sessions. Such a day sells only on a signal (never on
//!   rank or momentum) and refills empty slots by rank.
//!
//! With `blend = 0`, `trend_sma = 0` and `risk_days = 0` the strategy is
//! `momentum_rotation`, reason text included; the differential test below pins that
//! through the engine. Eligibility, the regime read and the sizing are the same
//! functions (`super::eligible_window`, `super::regime_risk_on`,
//! `super::hold_band_book`), so the two cannot drift apart silently.
//!
//! Fixed constants, not tunable on purpose: `HORIZONS = [63, 126, 252]`,
//! `REGIME_SYMBOL = "SPY"`, `ADV_DAYS = 20`, `MAX_DAILY_RATIO = 2.0` (see
//! `momentum_rotation` for why the last three are what they are).
//!
//! Survivorship: the universe is today's list of stored symbols, so names that died
//! during the window are missing and the result reads better than reality would.

use std::collections::{HashMap, HashSet};

use crate::domain::portfolio::StrategySpec;
use crate::domain::types::{Bar, Symbol};
use crate::traits::{PortfolioStrategy, StrategyContext, Target};

use super::{
    count, eligible_window, held_longs, hold_band_book, param, regime_risk_on, sorted, target,
};
pub use super::{ADV_DAYS, MAX_DAILY_RATIO, REGIME_SYMBOL};

pub const ID: &str = "momentum_guard";
/// The blended ranking's horizons, in sessions: about 3, 6 and 12 months.
pub const HORIZONS: [usize; 3] = [63, 126, 252];

pub fn spec() -> StrategySpec {
    StrategySpec {
        id: ID.into(),
        name: "Momentum with two guard signals".into(),
        description: "从选股池里挑最强的几只，配两个下跌信号：每隔几天把池子里的票按涨幅排名，买最靠前的 top_n 只，掉出前 hold_rank 名才换。大盘信号（regime_sma）：SPY 跌破自己的长期均线就全部卖出拿现金。个股信号（trend_sma）：一只票跌破自己的均线就卖、不买。".into(),
        steps: vec![
            "调仓日：每隔 rebalance_days 个交易日的收盘（offset 是从第几天开始数）。信号检查日：每隔 risk_days 个交易日的收盘，0 表示只在调仓日检查。决定的单子第二天开盘成交。".into(),
            "大盘信号：regime_sma > 0 时，SPY 收盘价低于它自己最近 regime_sma 天的均线，就全部卖出拿现金，不开新仓。".into(),
            "个股信号：trend_sma > 0 时，一只票的收盘价低于它自己最近 trend_sma 天的均线，持有的就卖，没持有的不买。".into(),
            "排名：blend = 1 时，过去 63、126、252 个交易日三段涨幅各自排名，取平均名次；blend = 0 时，跳过最近 skip 天，按之前 lookback 天的涨幅排名。能参与排名的条件：今天有行情、有足够长的连续日线、最近 20 天日均成交额 ≥ min_dollar_volume_m 百万美元、窗口里没有单日涨超 100% 或跌超 50% 的异常日。".into(),
            "调仓日还会卖出：排名掉出前 hold_rank 名的、涨幅不为正的、不再合格的。信号检查日不因为排名换仓。".into(),
            "有空位时，在排名前 hold_rank 名里从前到后买入还没持有、涨幅为正、通过个股信号的票，直到持仓数达到 top_n；找不到合适的就空着拿现金。每个新仓位 = 净值的 1/top_n；现金不够就把可用现金平分。继续持有的仓位不动。".into(),
            "risk_days 必须能整除 rebalance_days。两者都不小于 5 时，一周之内最多一个决定日，最多 top_n 卖加 top_n 买，每周不超过 10 笔成交；设得更小时由引擎的每周上限兜底。".into(),
        ],
        reason_help: "buy 后面是买入时的排名和涨幅；hold 表示继续持有；exit 后面是卖出原因：risk-off 是大盘信号，below its N-day average 是个股信号，其余是排名、涨幅或数据检查。带 signal check 的是信号检查日做的决定。".into(),
        params: vec![
            param("blend", "Blend 3/6/12-month ranks", 1.0, (0.0, 1.0), true, "1 = mean of the ranks on 63, 126 and 252 sessions (lookback and skip unused). 0 = one lookback that skips the last skip sessions."),
            param("lookback", "Lookback (sessions)", 126.0, (20.0, 504.0), true, "Only when blend = 0. 126 ≈ six months."),
            param("skip", "Skip most recent (sessions)", 21.0, (0.0, 63.0), true, "Only when blend = 0. Leave out the last month: short-term moves tend to reverse."),
            param("top_n", "Hold at most N", 5.0, (1.0, 5.0), true, "New positions are 1/N of equity each."),
            param("hold_rank", "Keep while rank ≤", 10.0, (1.0, 100.0), true, "The hold band: on a rebalance day a holding is sold when it falls below this rank. Must be ≥ top_n."),
            param("rebalance_days", "Rebalance every (sessions)", 5.0, (1.0, 63.0), true, "5 ≈ weekly."),
            param("offset", "Offset (sessions)", 0.0, (0.0, 62.0), true, "Which session of each cycle rebalances; must be below rebalance_days."),
            param("risk_days", "Check signals every (sessions)", 0.0, (0.0, 21.0), true, "Between rebalances, sell on the two signals and refill every N sessions. 0 = only on rebalance days. Must divide rebalance_days."),
            param("trend_sma", "Stock trend average (sessions)", 50.0, (0.0, 250.0), true, "Sell a holding, and never buy a name, whose close is below its own N-day average. 0 = off."),
            param("regime_sma", "SPY regime average (sessions)", 200.0, (0.0, 300.0), true, "Risk-off below SPY's N-day average: sell everything, buy nothing. 0 = off (and SPY is not required)."),
            param("min_dollar_volume_m", "Min daily dollar volume ($M)", 20.0, (0.0, 10_000.0), false, "Mean close × volume over the last 20 sessions. 0 = off."),
        ],
    }
}

#[derive(Debug, Clone)]
pub struct MomentumGuard {
    /// Rank on the mean of the `HORIZONS` ranks (true) or on one lookback (false).
    pub blend: bool,
    pub lookback: usize,
    pub skip: usize,
    pub top_n: usize,
    pub hold_rank: usize,
    pub rebalance_days: usize,
    pub offset: usize,
    /// Signal-check spacing in sessions; 0 = signals are read on rebalance days only.
    pub risk_days: usize,
    /// The stock signal's average; 0 = off.
    pub trend_sma: usize,
    /// The market signal's average on `REGIME_SYMBOL`; 0 = off.
    pub regime_sma: usize,
    pub min_dollar_volume_m: f64,
}

/// What kind of decision day `ctx.day_index` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Day {
    /// Full decision: signals, rank, momentum and eligibility can all sell.
    Rebalance,
    /// Only the two signals sell; empty slots are refilled by rank.
    SignalCheck,
}

/// An eligible symbol with its ranking numbers. `horizons` holds the
/// `HORIZONS` returns when blending (unused otherwise).
#[derive(Debug, Clone, Copy)]
struct Ranked<'a> {
    sym: &'a Symbol,
    strength: f64,
    horizons: [f64; 3],
}

impl MomentumGuard {
    /// From filled params (ranges already checked). Refuses the combinations a range
    /// cannot express.
    pub fn from_params(p: &HashMap<String, f64>) -> Result<Self, String> {
        let s = Self {
            blend: count(p, "blend") == 1,
            lookback: count(p, "lookback"),
            skip: count(p, "skip"),
            top_n: count(p, "top_n"),
            hold_rank: count(p, "hold_rank"),
            rebalance_days: count(p, "rebalance_days"),
            offset: count(p, "offset"),
            risk_days: count(p, "risk_days"),
            trend_sma: count(p, "trend_sma"),
            regime_sma: count(p, "regime_sma"),
            min_dollar_volume_m: p["min_dollar_volume_m"],
        };
        if s.hold_rank < s.top_n {
            return Err(format!(
                "hold_rank must be at least top_n (got hold_rank {}, top_n {}): otherwise a name bought at rank {} is sold at the next rebalance",
                s.hold_rank, s.top_n, s.top_n
            ));
        }
        if s.offset >= s.rebalance_days {
            return Err(format!(
                "offset must be less than rebalance_days (got offset {}, rebalance_days {}): it picks which session of each cycle decides",
                s.offset, s.rebalance_days
            ));
        }
        if s.risk_days > 0 && !s.rebalance_days.is_multiple_of(s.risk_days) {
            return Err(format!(
                "risk_days must divide rebalance_days (got risk_days {}, rebalance_days {}): signal checks sit on a fixed grid inside each cycle; 0 turns them off",
                s.risk_days, s.rebalance_days
            ));
        }
        Ok(s)
    }

    /// Bars in the ranking window: 253 when blending (a 252-session return needs
    /// both ends), else `lookback` back from `skip` sessions ago, both ends.
    fn need(&self) -> usize {
        if self.blend {
            HORIZONS[2] + 1
        } else {
            self.lookback + self.skip + 1
        }
    }

    /// Rebalance when `k = day_index − offset` is a multiple of `rebalance_days`, a
    /// signal check when it is a multiple of `risk_days` (and not a rebalance), else
    /// no decision. Before `offset`, nothing.
    fn day_kind(&self, day_index: usize) -> Option<Day> {
        let k = day_index.checked_sub(self.offset)?;
        if k.is_multiple_of(self.rebalance_days) {
            Some(Day::Rebalance)
        } else if self.risk_days > 0 && k.is_multiple_of(self.risk_days) {
            Some(Day::SignalCheck)
        } else {
            None
        }
    }

    /// Ranking numbers of an eligible window, or `None` when a number is unusable.
    fn measure<'a>(&self, sym: &'a Symbol, window: &[Bar]) -> Option<Ranked<'a>> {
        if self.blend {
            let last = window[HORIZONS[2]].close;
            let mut horizons = [0.0; 3];
            for (r, h) in horizons.iter_mut().zip(HORIZONS) {
                let then = window[HORIZONS[2] - h].close;
                *r = last / then - 1.0;
                if then <= 0.0 || !r.is_finite() {
                    return None;
                }
            }
            let strength = horizons.iter().sum::<f64>() / 3.0;
            (last > 0.0 && strength.is_finite()).then_some(Ranked {
                sym,
                strength,
                horizons,
            })
        } else {
            // Same arithmetic as `momentum_rotation::score`.
            let then = window[0].close;
            let momentum = window[self.lookback].close / then - 1.0;
            (then > 0.0 && momentum.is_finite()).then_some(Ranked {
                sym,
                strength: momentum,
                horizons: [momentum; 3],
            })
        }
    }

    /// Every eligible symbol, best first. Single lookback: strength descending, ties
    /// by name. Blend: per horizon, rank by return descending (ties by name, 1 =
    /// best); then order by the mean rank ascending, ties by name.
    fn rank<'a>(&self, ctx: &'a StrategyContext) -> Vec<Ranked<'a>> {
        // Name-sorted input + stable sorts = ties by name everywhere below.
        let mut ranked: Vec<Ranked> = sorted(ctx.bars)
            .into_iter()
            .filter_map(|(sym, bars)| {
                let window = eligible_window(bars, ctx.ts, self.need(), self.min_dollar_volume_m)?;
                self.measure(sym, window)
            })
            .collect();
        if !self.blend {
            ranked.sort_by(|a, b| b.strength.total_cmp(&a.strength));
            return ranked;
        }
        let n = ranked.len();
        // The sum of the three ranks orders exactly as their mean, without division.
        let mut rank_sum = vec![0usize; n];
        for h in 0..HORIZONS.len() {
            let mut by_h: Vec<usize> = (0..n).collect();
            by_h.sort_by(|&a, &b| ranked[b].horizons[h].total_cmp(&ranked[a].horizons[h]));
            for (pos, &i) in by_h.iter().enumerate() {
                rank_sum[i] += pos + 1;
            }
        }
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| rank_sum[i]);
        order.into_iter().map(|i| ranked[i]).collect()
    }

    /// The stock signal: true when it is off, or when the symbol has `trend_sma`
    /// bars and its last close is above their mean. Short of history = not in an
    /// uptrend. Reads the context bars as they are; no eligibility needed.
    fn uptrend(&self, bars: &[Bar]) -> bool {
        let n = self.trend_sma;
        if n == 0 {
            return true;
        }
        match bars.last() {
            Some(last) if bars.len() >= n => {
                let avg = bars[bars.len() - n..].iter().map(|b| b.close).sum::<f64>() / n as f64;
                last.close > avg
            }
            _ => false,
        }
    }

    /// The momentum part of a reason, e.g. `mom(126,21) +12.3%` or
    /// `blend 3m +4.0% 6m +9.1% 12m +30.2%`.
    fn desc(&self, r: &Ranked) -> String {
        if self.blend {
            let [m3, m6, m12] = r.horizons.map(|x| x * 100.0);
            format!("blend 3m {m3:+.1}% 6m {m6:+.1}% 12m {m12:+.1}%")
        } else {
            format!(
                "mom({},{}) {:+.1}%",
                self.lookback,
                self.skip,
                r.strength * 100.0
            )
        }
    }
}

impl PortfolioStrategy for MomentumGuard {
    fn id(&self) -> &'static str {
        ID
    }

    fn lookback(&self) -> usize {
        self.need()
            .max(self.trend_sma)
            .max(self.regime_sma)
            .max(ADV_DAYS)
    }

    fn required_symbols(&self) -> Vec<Symbol> {
        if self.regime_sma > 0 {
            vec![Symbol::from(REGIME_SYMBOL)]
        } else {
            Vec::new()
        }
    }

    fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
        let day = self.day_kind(ctx.day_index)?;
        if ctx.equity <= 0.0 {
            return None; // weights of nothing; the engine places no orders either
        }

        let ranked = self.rank(ctx);
        let total = ranked.len();
        let rank_of: HashMap<&Symbol, (usize, Ranked)> = ranked
            .iter()
            .enumerate()
            .map(|(i, r)| (r.sym, (i + 1, *r)))
            .collect();

        let held = held_longs(ctx);

        // The market signal overrides everything, on both kinds of day.
        if !regime_risk_on(ctx, self.regime_sma) {
            let reason = format!(
                "exit: risk-off, {REGIME_SYMBOL} below its {}-day average",
                self.regime_sma
            );
            return Some(
                held.iter()
                    .map(|(sym, _, _)| target(sym, 0.0, reason.clone()))
                    .collect(),
            );
        }

        let mut exits: Vec<Target> = Vec::new();
        let mut kept: Vec<Target> = Vec::new();
        for (sym, bars, cur_w) in &held {
            if bars.last().is_none_or(|b| b.ts != ctx.ts) {
                kept.push(target(sym, *cur_w, "hold: no bar today".into()));
                continue;
            }
            let trend_exit = |suffix: &str| {
                target(
                    sym,
                    0.0,
                    format!(
                        "exit: close below its {}-day average{suffix}",
                        self.trend_sma
                    ),
                )
            };
            match day {
                Day::SignalCheck => {
                    if self.uptrend(bars) {
                        kept.push(target(sym, *cur_w, "hold: signal check".into()));
                    } else {
                        exits.push(trend_exit(" (signal check)"));
                    }
                }
                Day::Rebalance => match rank_of.get(sym) {
                    None => exits.push(target(
                        sym,
                        0.0,
                        "exit: no longer eligible (history, liquidity or data check)".into(),
                    )),
                    Some(_) if !self.uptrend(bars) => exits.push(trend_exit("")),
                    Some((_, r)) if r.strength <= 0.0 => exits.push(target(
                        sym,
                        0.0,
                        format!("exit: momentum {:.1}% is not positive", r.strength * 100.0),
                    )),
                    Some(&(k, _)) if k > self.hold_rank => exits.push(target(
                        sym,
                        0.0,
                        format!(
                            "exit: rank {k}/{total} is below the hold line {}",
                            self.hold_rank
                        ),
                    )),
                    Some((k, r)) => kept.push(target(
                        sym,
                        *cur_w,
                        format!(
                            "hold: {}, rank {k}/{total} (hold while <= {})",
                            self.desc(r),
                            self.hold_rank
                        ),
                    )),
                },
            }
        }

        // Entries: best first, inside the hold band, not held (a name exiting today counts
        // as held), with positive strength and passing the stock signal. The hold-band
        // limit matters once the stock signal can skip leaders: without it the scan walks
        // down to, say, rank 12, buys it, and the next rebalance sells it for being below
        // the hold line. If nothing inside the band qualifies the slot stays in cash.
        let held_names: HashSet<&Symbol> = held.iter().map(|(s, _, _)| *s).collect();
        let slots = self.top_n.saturating_sub(kept.len());
        let suffix = match day {
            Day::Rebalance => "",
            Day::SignalCheck => " (refill at a signal check)",
        };
        let entries: Vec<(&Symbol, String)> = ranked
            .iter()
            .enumerate()
            .filter(|(i, r)| {
                *i < self.hold_rank
                    && r.strength > 0.0
                    && !held_names.contains(r.sym)
                    && ctx.bars.get(r.sym).is_some_and(|b| self.uptrend(b))
            })
            .take(slots)
            .map(|(i, r)| {
                (
                    r.sym,
                    format!("buy: {}, rank {}/{total}{suffix}", self.desc(r), i + 1),
                )
            })
            .collect();

        Some(hold_band_book(
            exits,
            kept,
            entries,
            self.top_n,
            ctx.max_gross,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::backtest::Window;
    use crate::engine::portfolio::{run_portfolio, PortfolioConfig};
    use crate::engine::strategies::{build, registry, MomentumRotation};
    use chrono::Datelike;
    use std::sync::Mutex;

    const DAY: i64 = 86_400_000;

    /// Single lookback 4, skip 1 (window of 6 bars; momentum = close[4] / close[0] − 1),
    /// every signal off, deciding every session.
    fn strat(top_n: usize, hold_rank: usize) -> MomentumGuard {
        MomentumGuard {
            blend: false,
            lookback: 4,
            skip: 1,
            top_n,
            hold_rank,
            rebalance_days: 1,
            offset: 0,
            risk_days: 0,
            trend_sma: 0,
            regime_sma: 0,
            min_dollar_volume_m: 0.0,
        }
    }

    fn rotation_twin(g: &MomentumGuard) -> MomentumRotation {
        MomentumRotation {
            lookback: g.lookback,
            skip: g.skip,
            top_n: g.top_n,
            hold_rank: g.hold_rank,
            rebalance_days: g.rebalance_days,
            offset: g.offset,
            regime_sma: g.regime_sma,
            min_dollar_volume_m: g.min_dollar_volume_m,
        }
    }

    /// Bars on days 0.. with these closes (open = close), volume 1.
    fn bars(sym: &str, closes: &[f64]) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, &c)| Bar {
                symbol: Symbol::from(sym),
                ts: i as i64 * DAY,
                open: c,
                high: c,
                low: c,
                close: c,
                volume: 1.0,
            })
            .collect()
    }

    /// Six bars, today = day 5.
    const TODAY: i64 = 5 * DAY;

    fn universe(series: Vec<Vec<Bar>>) -> HashMap<Symbol, Vec<Bar>> {
        series
            .into_iter()
            .map(|s| (s[0].symbol.clone(), s))
            .collect()
    }

    fn view(u: &HashMap<Symbol, Vec<Bar>>) -> HashMap<Symbol, &[Bar]> {
        u.iter().map(|(s, b)| (s.clone(), b.as_slice())).collect()
    }

    fn decide(
        s: &dyn PortfolioStrategy,
        u: &HashMap<Symbol, Vec<Bar>>,
        today: i64,
        day_index: usize,
        positions: &[(&str, f64)],
        equity: f64,
    ) -> Option<Vec<Target>> {
        let bars = view(u);
        let positions: HashMap<Symbol, f64> = positions
            .iter()
            .map(|(s, q)| (Symbol::from(*s), *q))
            .collect();
        s.targets(&StrategyContext {
            ts: today,
            bars: &bars,
            positions: &positions,
            equity,
            day_index,
            max_gross: 1.0,
        })
    }

    fn run(
        s: &MomentumGuard,
        u: &HashMap<Symbol, Vec<Bar>>,
        positions: &[(&str, f64)],
        equity: f64,
    ) -> Option<Vec<Target>> {
        decide(s, u, TODAY, 0, positions, equity)
    }

    fn rows(book: &[Target]) -> Vec<(&str, f64)> {
        book.iter().map(|t| (t.symbol.as_str(), t.weight)).collect()
    }

    fn syms(book: &[Target]) -> Vec<&str> {
        book.iter().map(|t| t.symbol.as_str()).collect()
    }

    fn reason<'a>(book: &'a [Target], sym: &str) -> &'a str {
        &book
            .iter()
            .find(|t| t.symbol.as_str() == sym)
            .unwrap()
            .reason
    }

    // ---- blended ranking ----------------------------------------------------------

    fn blended(top_n: usize, hold_rank: usize) -> MomentumGuard {
        MomentumGuard {
            blend: true,
            ..strat(top_n, hold_rank)
        }
    }

    /// 253 bars (days 0..=252, today = day 252) whose 63/126/252-session returns are
    /// `r`. The bars the returns read, days 0, 126 and 189, sit at the 12-, 6- and
    /// 3-month bases and day 252 at 100. Every other close is 1% above its segment's
    /// base, so reading a horizon one session off changes the return.
    fn horizons(sym: &str, r: [f64; 3]) -> Vec<Bar> {
        let [r3, r6, r12] = r;
        let closes: Vec<f64> = (0..=252)
            .map(|i| {
                let base = match i {
                    0..=125 => 100.0 / (1.0 + r12),
                    126..=188 => 100.0 / (1.0 + r6),
                    189..=251 => 100.0 / (1.0 + r3),
                    _ => 100.0,
                };
                if [0, 126, 189, 252].contains(&i) {
                    base
                } else {
                    base * 1.01
                }
            })
            .collect();
        bars(sym, &closes)
    }

    const BLEND_TODAY: i64 = 252 * DAY;

    fn run_blend(
        s: &MomentumGuard,
        u: &HashMap<Symbol, Vec<Bar>>,
        positions: &[(&str, f64)],
    ) -> Vec<Target> {
        decide(s, u, BLEND_TODAY, 0, positions, 100_000.0).unwrap()
    }

    #[test]
    fn blend_orders_by_the_mean_of_three_horizon_ranks() {
        // Ranks per horizon (3m, 6m, 12m): A 1,3,2 = 6; B 3,1,1 = 5; C 2,2,3 = 7.
        // No single horizon would give B, A, C.
        let u = universe(vec![
            horizons("A", [0.30, 0.05, 0.20]),
            horizons("B", [0.10, 0.20, 0.40]),
            horizons("C", [0.20, 0.10, 0.10]),
        ]);
        let book = run_blend(&blended(3, 3), &u, &[]);
        assert_eq!(syms(&book), ["B", "A", "C"]);
        assert_eq!(
            reason(&book, "B"),
            "buy: blend 3m +10.0% 6m +20.0% 12m +40.0%, rank 1/3"
        );
        assert_eq!(
            reason(&book, "C"),
            "buy: blend 3m +20.0% 6m +10.0% 12m +10.0%, rank 3/3"
        );
        // strength = mean of the three returns: a held B at rank 1 is kept and the
        // exit test on it reads that mean, which is positive.
        let s = blended(1, 3);
        let ranked = {
            let bars = view(&u);
            let positions = HashMap::new();
            let ctx = StrategyContext {
                ts: BLEND_TODAY,
                bars: &bars,
                positions: &positions,
                equity: 1.0,
                day_index: 0,
                max_gross: 1.0,
            };
            s.rank(&ctx)
                .iter()
                .map(|r| (r.sym.to_string(), r.strength))
                .collect::<Vec<_>>()
        };
        assert_eq!(ranked[0].0, "B");
        assert!((ranked[0].1 - (0.10 + 0.20 + 0.40) / 3.0).abs() < 1e-12);
    }

    #[test]
    fn blend_orders_by_mean_rank_not_mean_return() {
        // Ranks (3m, 6m, 12m): A 1,3,3 = 7; B 2,1,1 = 4; C 3,2,2 = 7.
        // Mean returns: A +27.3%, B +10%, C +5%, which would put A first: one lucky
        // horizon must not carry a name.
        let u = universe(vec![
            horizons("A", [0.80, 0.01, 0.01]),
            horizons("B", [0.10, 0.10, 0.10]),
            horizons("C", [0.05, 0.05, 0.05]),
        ]);
        let book = run_blend(&blended(3, 3), &u, &[]);
        // B first; A and C tie on 7 and break by name.
        assert_eq!(syms(&book), ["B", "A", "C"]);
        // Each return reads exactly 63, 126 and 252 sessions back; one session
        // later would give 3m +78.2% here.
        assert_eq!(
            reason(&book, "A"),
            "buy: blend 3m +80.0% 6m +1.0% 12m +1.0%, rank 2/3"
        );
        assert_eq!(
            reason(&book, "C"),
            "buy: blend 3m +5.0% 6m +5.0% 12m +5.0%, rank 3/3"
        );
    }

    #[test]
    fn blend_ties_on_mean_rank_break_by_name() {
        // Rock-paper-scissors: every name's ranks sum to 6.
        let u = universe(vec![
            horizons("Z", [0.30, 0.20, 0.10]), // 1, 2, 3
            horizons("M", [0.20, 0.10, 0.30]), // 2, 3, 1
            horizons("A", [0.10, 0.30, 0.20]), // 3, 1, 2
        ]);
        let book = run_blend(&blended(3, 3), &u, &[]);
        assert_eq!(syms(&book), ["A", "M", "Z"]);
        // A tie inside one horizon also breaks by name: P and Q share every return,
        // so P ranks ahead of Q on each horizon and overall.
        let u = universe(vec![
            horizons("Q", [0.10, 0.10, 0.10]),
            horizons("P", [0.10, 0.10, 0.10]),
        ]);
        assert_eq!(syms(&run_blend(&blended(1, 1), &u, &[])), ["P"]);
    }

    #[test]
    fn blend_needs_253_bars_and_a_negative_mean_is_not_bought() {
        let short = {
            let mut b = horizons("S", [0.5, 0.5, 0.5]);
            b.remove(0); // 252 bars: one short of a 12-month return
            b
        };
        let u = universe(vec![short, horizons("N", [-0.2, -0.1, 0.05])]);
        // S is not eligible; N is ranked 1/1 but its mean is negative.
        assert_eq!(run_blend(&blended(2, 2), &u, &[]), vec![]);
        let book = run_blend(&blended(2, 2), &u, &[("N", 10.0)]);
        assert_eq!(
            reason(&book, "N"),
            "exit: momentum -8.3% is not positive",
            "mean of -20%, -10%, +5%"
        );
    }

    // ---- single lookback = momentum_rotation --------------------------------------

    /// Deterministic noise: closes of a random walk with drift, `n` bars.
    fn walk(seed: u64, n: usize, drift: f64, step: f64) -> Vec<f64> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 1);
        let mut closes = vec![100.0];
        for _ in 1..n {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let u = (x >> 11) as f64 / (1u64 << 53) as f64; // [0, 1)
            let last = *closes.last().unwrap();
            closes.push(last * (1.0 + drift + (u - 0.5) * step));
        }
        closes
    }

    #[test]
    fn single_lookback_mode_ranks_and_decides_as_momentum_rotation() {
        let n = 30;
        let today = (n as i64 - 1) * DAY;
        let u = universe(
            (0..10u64)
                .map(|k| {
                    let closes = walk(k, n, (k as f64 - 4.5) * 0.002, 0.06);
                    bars(&format!("S{k}"), &closes)
                })
                .collect(),
        );
        let g = MomentumGuard {
            lookback: 10,
            skip: 2,
            ..strat(3, 5)
        };
        let r = rotation_twin(&g);
        for held in [
            vec![],
            vec![("S9", 100.0)],
            vec![("S0", 50.0), ("S5", 200.0), ("S8", 300.0)],
            vec![("S1", 100.0), ("S2", 100.0), ("S7", 100.0), ("S9", 100.0)],
        ] {
            let a = decide(&g, &u, today, 0, &held, 100_000.0);
            let b = decide(&r, &u, today, 0, &held, 100_000.0);
            assert!(a.as_ref().is_some_and(|x| !x.is_empty()));
            assert_eq!(a, b, "held {held:?}");
        }
    }

    // ---- the two signals ----------------------------------------------------------

    /// Six-bar series (lookback 4, skip 1) used by the signal tests. Momentum and the
    /// 3-day trend (last close vs the mean of the last three) of each:
    fn signal_universe() -> HashMap<Symbol, Vec<Bar>> {
        universe(vec![
            bars("A", &[100.0, 100.0, 100.0, 100.0, 150.0, 150.0]), // +50%, up
            bars("B", &[100.0, 100.0, 100.0, 100.0, 130.0, 130.0]), // +30%, up
            bars("C", &[100.0, 100.0, 100.0, 100.0, 120.0, 120.0]), // +20%, up
            bars("R", &[100.0, 100.0, 100.0, 100.0, 110.0, 110.0]), // +10%, up
            bars("D", &[100.0, 100.0, 100.0, 90.0, 90.0, 95.0]),    // −10%, up
            bars("T", &[100.0, 100.0, 100.0, 100.0, 90.0, 80.0]),   // −10%, down
            // +60% but the close fell below its 3-day average: never bought.
            bars("F", &[100.0, 100.0, 100.0, 170.0, 160.0, 130.0]),
        ])
    }

    fn with_spy(mut u: HashMap<Symbol, Vec<Bar>>, last: f64) -> HashMap<Symbol, Vec<Bar>> {
        u.insert(
            Symbol::from("SPY"),
            bars("SPY", &[400.0, 400.0, 400.0, 400.0, 400.0, last]),
        );
        u
    }

    fn trend3(top_n: usize, hold_rank: usize) -> MomentumGuard {
        MomentumGuard {
            trend_sma: 3,
            ..strat(top_n, hold_rank)
        }
    }

    #[test]
    fn the_stock_signal_alone_sells_and_refuses_to_buy_a_downtrend() {
        // F ranks first (+60%) but is below its average: skipped, A and B bought.
        let s = trend3(2, 3);
        let book = run(&s, &signal_universe(), &[], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.5), ("B", 0.5)]);
        assert_eq!(reason(&book, "A"), "buy: mom(4,1) +50.0%, rank 2/7");
        // Held F, inside the hold band: sold on the signal.
        let book = run(&trend3(2, 7), &signal_universe(), &[("F", 10.0)], 100_000.0).unwrap();
        assert_eq!(reason(&book, "F"), "exit: close below its 3-day average");
        // Signal off: F is the first buy.
        let book = run(&strat(2, 2), &signal_universe(), &[], 100_000.0).unwrap();
        assert_eq!(syms(&book), ["F", "A"]);
    }

    #[test]
    fn entries_stay_inside_the_hold_band() {
        // F ranks first but is below its average; A is rank 2, B rank 3. With the hold
        // line at 2 the scan stops at A: buying B at rank 3 would only set up a sale on
        // rank at the next rebalance. The second slot stays in cash.
        let book = run(&trend3(2, 2), &signal_universe(), &[], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.5)]);
        // Held A with the hold line at 1: A goes on rank and nothing replaces it, since
        // the only name inside the band (F) fails the stock signal.
        let book = run(&trend3(1, 1), &signal_universe(), &[("A", 10.0)], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.0)]);
        assert_eq!(
            reason(&book, "A"),
            "exit: rank 2/7 is below the hold line 1"
        );
    }

    #[test]
    fn the_market_signal_alone_sells_everything_and_buys_nothing() {
        let s = MomentumGuard {
            regime_sma: 3,
            ..strat(2, 7)
        };
        let down = with_spy(signal_universe(), 390.0);
        let book = run(&s, &down, &[("A", 10.0), ("F", 10.0)], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.0), ("F", 0.0)]);
        assert_eq!(
            reason(&book, "A"),
            "exit: risk-off, SPY below its 3-day average"
        );
        assert_eq!(run(&s, &down, &[], 100_000.0), Some(vec![]));
        // SPY above its average: risk-on, F (the stock signal is off) is kept.
        let up = with_spy(signal_universe(), 410.0);
        let book = run(&s, &up, &[("F", 10.0)], 100_000.0).unwrap();
        assert!(reason(&book, "F").starts_with("hold: mom(4,1) +60.0%, rank 1/"));
        // SPY missing: risk-off.
        assert_eq!(run(&s, &signal_universe(), &[], 100_000.0), Some(vec![]));
    }

    #[test]
    fn both_signals_together() {
        let s = MomentumGuard {
            regime_sma: 3,
            ..trend3(2, 7)
        };
        // Risk-off wins over the stock signal for a name that fails both.
        let down = with_spy(signal_universe(), 390.0);
        let book = run(&s, &down, &[("F", 10.0)], 100_000.0).unwrap();
        assert_eq!(
            reason(&book, "F"),
            "exit: risk-off, SPY below its 3-day average"
        );
        // Risk-on: F goes on the stock signal, A and B come in.
        let up = with_spy(signal_universe(), 410.0);
        let book = run(&s, &up, &[("F", 10.0)], 100_000.0).unwrap();
        assert_eq!(syms(&book), ["F", "A", "B"]);
        assert_eq!(reason(&book, "F"), "exit: close below its 3-day average");
    }

    #[test]
    fn rebalance_day_exit_precedence_eligibility_trend_momentum_rank() {
        let mut u = signal_universe();
        // J: a 2.5x day (ineligible) and also below its 3-day average.
        u.insert(
            Symbol::from("J"),
            bars("J", &[100.0, 100.0, 250.0, 250.0, 260.0, 200.0]),
        );
        // Ranks: F 1, A 2, B 3, C 4, R 5, D 6, T 7 (D and T tie at −10%, by name).
        let s = trend3(3, 4);
        let held = [("J", 1.0), ("T", 1.0), ("D", 1.0), ("R", 1.0)];
        let book = run(&s, &u, &held, 100_000.0).unwrap();
        assert_eq!(
            reason(&book, "J"),
            "exit: no longer eligible (history, liquidity or data check)"
        );
        // T: down, −10% and rank 7: the trend reason comes first.
        assert_eq!(reason(&book, "T"), "exit: close below its 3-day average");
        // D: up, −10% and rank 6: momentum before rank.
        assert_eq!(reason(&book, "D"), "exit: momentum -10.0% is not positive");
        // R: up, +10%, rank 5 beyond the hold line 4.
        assert_eq!(
            reason(&book, "R"),
            "exit: rank 5/7 is below the hold line 4"
        );
        // Exits by name, then entries by rank (F skipped on its trend).
        assert_eq!(syms(&book), ["D", "J", "R", "T", "A", "B", "C"]);

        // A name exiting today counts as held: with four slots the scan passes A, B,
        // C (F skipped) and reaches R at rank 5, which is not bought back.
        let book = run(&trend3(4, 4), &u, &held, 100_000.0).unwrap();
        assert_eq!(syms(&book), ["D", "J", "R", "T", "A", "B", "C"]);
        assert_eq!(
            reason(&book, "R"),
            "exit: rank 5/7 is below the hold line 4"
        );
    }

    #[test]
    fn single_lookback_ties_break_by_name() {
        let up = [100.0, 100.0, 100.0, 100.0, 120.0, 120.0];
        let u = universe(vec![bars("Y", &up), bars("X", &up)]);
        let book = run(&strat(1, 1), &u, &[], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("X", 1.0)]);
        assert_eq!(reason(&book, "X"), "buy: mom(4,1) +20.0%, rank 1/2");
    }

    #[test]
    fn zero_momentum_is_not_positive() {
        let u = universe(vec![bars("Z", &[100.0; 6])]);
        // Not bought ...
        assert_eq!(run(&strat(1, 1), &u, &[], 100_000.0), Some(vec![]));
        // ... and sold if held.
        let book = run(&strat(1, 1), &u, &[("Z", 10.0)], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("Z", 0.0)]);
        assert_eq!(reason(&book, "Z"), "exit: momentum 0.0% is not positive");
    }

    #[test]
    fn a_held_name_without_a_bar_today_is_kept_on_both_kinds_of_day() {
        let mut u = signal_universe();
        // H's last bar is yesterday (halted, or a missing file day). Judged on its
        // stale bars it would be ineligible (5 bars) and below its 3-day average.
        u.insert(
            Symbol::from("H"),
            bars("H", &[100.0, 100.0, 100.0, 100.0, 50.0]),
        );
        let s = checker(1, 1);
        for day_index in [0, 5] {
            let book = decide(&s, &u, TODAY, day_index, &[("H", 100.0)], 100_000.0).unwrap();
            // Kept at qty × last seen close / equity; it fills the one slot, so
            // nothing is bought.
            assert_eq!(rows(&book), [("H", 0.05)], "day {day_index}");
            assert_eq!(reason(&book, "H"), "hold: no bar today");
        }
    }

    /// Rebalance every 10, check signals every 5: day 5 is a signal check.
    fn checker(top_n: usize, hold_rank: usize) -> MomentumGuard {
        MomentumGuard {
            rebalance_days: 10,
            risk_days: 5,
            ..trend3(top_n, hold_rank)
        }
    }

    #[test]
    fn a_signal_check_sells_only_on_signals() {
        let mut u = signal_universe();
        // K: ineligible (2.5x day) but above its 3-day average.
        u.insert(
            Symbol::from("K"),
            bars("K", &[100.0, 100.0, 250.0, 250.0, 260.0, 270.0]),
        );
        let held = [("D", 1.0), ("K", 1.0), ("R", 1.0), ("T", 1.0)];
        // Same book, same day, rebalance vs signal check.
        let s = checker(3, 4);
        // On a rebalance day all four go (on momentum, eligibility, rank and trend)
        // and A, B, C (ranks 2 to 4) come in.
        let rebalance = decide(&s, &u, TODAY, 0, &held, 100_000.0).unwrap();
        assert_eq!(syms(&rebalance), ["D", "K", "R", "T", "A", "B", "C"]);
        let check = decide(&s, &u, TODAY, 5, &held, 100_000.0).unwrap();
        // D (negative momentum), K (ineligible) and R (rank 5, beyond 4) are kept; only
        // T, below its average, goes. Three kept fill top_n: nothing is bought.
        assert_eq!(syms(&check), ["T", "D", "K", "R"]);
        assert_eq!(
            reason(&check, "T"),
            "exit: close below its 3-day average (signal check)"
        );
        // Kept at their current weight: 1 share × last close / 100k.
        let w: HashMap<&str, f64> = rows(&check).into_iter().collect();
        for (k, close) in [("D", 95.0), ("K", 270.0), ("R", 110.0)] {
            assert_eq!(reason(&check, k), "hold: signal check");
            assert!((w[k] - close / 100_000.0).abs() < 1e-15, "{k}");
        }
    }

    #[test]
    fn a_signal_check_refills_empty_slots_by_rank() {
        let s = checker(3, 4);
        // A held (kept at its weight), T sold on its trend: two slots, F skipped on
        // its trend, so B and C (ranks 3 and 4, inside the hold band) come in.
        let book = decide(
            &s,
            &signal_universe(),
            TODAY,
            5,
            &[("A", 100.0), ("T", 100.0)],
            100_000.0,
        )
        .unwrap();
        assert_eq!(syms(&book), ["T", "B", "C", "A"]);
        assert_eq!(
            reason(&book, "B"),
            "buy: mom(4,1) +30.0%, rank 3/7 (refill at a signal check)"
        );
        // A: 100 × 150 / 100k = 15%, kept as is; entries min(1/3, 85% / 2) = 1/3.
        let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
        assert!((w["A"] - 0.15).abs() < 1e-12);
        assert!((w["B"] - 1.0 / 3.0).abs() < 1e-12 && (w["C"] - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn no_refill_at_a_signal_check_when_risk_off() {
        let s = MomentumGuard {
            regime_sma: 3,
            ..checker(3, 3)
        };
        let down = with_spy(signal_universe(), 390.0);
        let book = decide(&s, &down, TODAY, 5, &[("A", 100.0)], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.0)]);
        assert_eq!(
            reason(&book, "A"),
            "exit: risk-off, SPY below its 3-day average"
        );
        assert_eq!(decide(&s, &down, TODAY, 5, &[], 100_000.0), Some(vec![]));
    }

    #[test]
    fn which_days_decide() {
        use Day::{Rebalance as R, SignalCheck as C};
        let s = MomentumGuard {
            rebalance_days: 20,
            risk_days: 5,
            offset: 3,
            ..strat(2, 2)
        };
        let kinds: Vec<(usize, Day)> = (0..50)
            .filter_map(|d| s.day_kind(d).map(|k| (d, k)))
            .collect();
        assert_eq!(
            kinds,
            [
                (3, R),
                (8, C),
                (13, C),
                (18, C),
                (23, R),
                (28, C),
                (33, C),
                (38, C),
                (43, R),
                (48, C)
            ]
        );
        let s = MomentumGuard {
            rebalance_days: 5,
            risk_days: 0,
            offset: 2,
            ..strat(2, 2)
        };
        let days: Vec<usize> = (0..15).filter(|&d| s.day_kind(d).is_some()).collect();
        assert_eq!(days, [2, 7, 12]);
        assert!((0..15).all(|d| s.day_kind(d) != Some(C)));
        // targets() answers on those days only.
        let u = signal_universe();
        let some = |d| decide(&s, &u, TODAY, d, &[], 1.0).is_some();
        assert!(some(2) && some(7) && !some(0) && !some(3) && !some(5));
        // ... and not when there is no equity.
        assert_eq!(decide(&s, &u, TODAY, 2, &[], 0.0), None);
    }

    #[test]
    fn uptrend_needs_trend_sma_bars() {
        let s = MomentumGuard {
            trend_sma: 5,
            ..strat(1, 1)
        };
        let rising = bars("X", &[100.0, 101.0, 102.0, 103.0, 104.0]);
        assert!(s.uptrend(&rising));
        assert!(!s.uptrend(&rising[1..]), "4 bars for a 5-day average");
        assert!(!s.uptrend(&[]));
        // Equal to the average is not above it.
        assert!(!s.uptrend(&bars("X", &[100.0; 5])));
        assert!(strat(1, 1).uptrend(&[]), "trend_sma 0 = off");
        // The average is the last trend_sma closes, today included: with 3, the
        // mean of 60, 110, 100 is 90 and 100 is above it. A window that ends
        // yesterday (103.3), is one bar longer (102.5) or one bar shorter (105)
        // would each say no.
        let t3 = MomentumGuard {
            trend_sma: 3,
            ..strat(1, 1)
        };
        assert!(t3.uptrend(&bars("X", &[140.0, 60.0, 110.0, 100.0])));
        // A held name short of trend history is sold at a signal check.
        let c = MomentumGuard {
            rebalance_days: 10,
            risk_days: 5,
            trend_sma: 7,
            ..strat(1, 1)
        };
        let u = signal_universe();
        let book = decide(&c, &u, TODAY, 5, &[("A", 1.0)], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.0)], "6 bars for a 7-day average");
    }

    #[test]
    fn lookback_covers_every_window_and_spy_is_required_only_with_the_filter() {
        let (s, _) = build(ID, &HashMap::new()).unwrap();
        assert_eq!(s.lookback(), 253, "max(253, 50, 200, 20)");
        assert_eq!(s.required_symbols(), [Symbol::from("SPY")]);
        let g = MomentumGuard {
            lookback: 126,
            skip: 21,
            ..strat(1, 1)
        };
        assert_eq!(g.lookback(), 148);
        assert!(g.required_symbols().is_empty());
        assert_eq!(strat(1, 1).lookback(), ADV_DAYS, "max(6, 0, 0, 20)");
        let t = MomentumGuard {
            trend_sma: 250,
            ..g.clone()
        };
        assert_eq!(t.lookback(), 250);
        let r = MomentumGuard {
            regime_sma: 300,
            ..g
        };
        assert_eq!(r.lookback(), 300);
        assert_eq!(r.required_symbols(), [Symbol::from("SPY")]);
        let b = MomentumGuard {
            blend: true,
            lookback: 504,
            skip: 63,
            ..strat(1, 1)
        };
        assert_eq!(b.lookback(), 253, "lookback and skip unused when blending");
    }

    #[test]
    fn build_validates_and_fills_the_defaults() {
        let p = |kv: &[(&str, f64)]| -> HashMap<String, f64> {
            kv.iter().map(|(k, v)| (k.to_string(), *v)).collect()
        };
        let err = |kv: &[(&str, f64)]| build(ID, &p(kv)).err().unwrap();
        assert!(err(&[("hold_rank", 3.0)]).contains("hold_rank must be at least top_n"));
        assert!(
            err(&[("offset", 5.0)]).contains("offset must be less than rebalance_days"),
            "rebalance_days defaults to 5"
        );
        let e = err(&[("rebalance_days", 20.0), ("risk_days", 3.0)]);
        assert!(e.contains("risk_days must divide rebalance_days"), "{e}");
        assert!(build(ID, &p(&[("blend", 2.0)])).is_err());
        assert!(build(ID, &p(&[("top_n", 6.0)])).is_err());
        assert!(build(ID, &p(&[("rebalance_days", 20.0), ("risk_days", 5.0)])).is_ok());
        assert!(build(ID, &p(&[("risk_days", 5.0)])).is_ok(), "5 divides 5");
        assert!(
            build(ID, &p(&[("top_n", 5.0), ("hold_rank", 5.0)])).is_ok(),
            "hold_rank may equal top_n"
        );

        let (s, filled) = build(ID, &HashMap::new()).unwrap();
        assert_eq!(s.id(), ID);
        // The spec's table: key, default, min, max, whole number.
        let want = [
            ("blend", 1.0, 0.0, 1.0, true),
            ("lookback", 126.0, 20.0, 504.0, true),
            ("skip", 21.0, 0.0, 63.0, true),
            ("top_n", 5.0, 1.0, 5.0, true),
            ("hold_rank", 10.0, 1.0, 100.0, true),
            ("rebalance_days", 5.0, 1.0, 63.0, true),
            ("offset", 0.0, 0.0, 62.0, true),
            ("risk_days", 0.0, 0.0, 21.0, true),
            ("trend_sma", 50.0, 0.0, 250.0, true),
            ("regime_sma", 200.0, 0.0, 300.0, true),
            ("min_dollar_volume_m", 20.0, 0.0, 10_000.0, false),
        ];
        let params = spec().params;
        assert_eq!(params.len(), want.len());
        for (p, w) in params.iter().zip(want) {
            assert_eq!((p.key.as_str(), p.default, p.min, p.max, p.integer), w);
        }
        assert_eq!(filled.len(), want.len());
        for (k, v, ..) in want {
            assert_eq!(filled[k], v, "{k}");
        }
        // First in the registry: the page selects it by default.
        assert_eq!(registry()[0].id, ID);
    }

    #[test]
    fn kept_weights_stay_entries_get_one_over_n_or_what_is_free() {
        let u = universe(vec![
            bars("A", &[100.0, 100.0, 100.0, 100.0, 150.0, 150.0]),
            bars("B", &[100.0, 100.0, 100.0, 100.0, 140.0, 140.0]),
            bars("C", &[100.0, 100.0, 100.0, 100.0, 130.0, 130.0]),
            bars("D", &[100.0, 100.0, 100.0, 100.0, 120.0, 120.0]),
        ]);
        // B 60%, C 30% kept as they are (not re-equalised to 1/3); A gets the 10% left.
        let book = run(
            &trend3(3, 4),
            &u,
            &[("B", 428.571_428_571_428_6), ("C", 230.769_230_769_230_8)],
            100_000.0,
        )
        .unwrap();
        let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
        assert!((w["B"] - 0.6).abs() < 1e-9 && (w["C"] - 0.3).abs() < 1e-9);
        assert!((w["A"] - 0.1).abs() < 1e-9, "min(1/3, 0.1 / 1)");
        assert_eq!(book.len(), 3);
        // Kept over 100% are scaled back to it, in proportion; nothing for entries.
        let over = run(
            &trend3(3, 4),
            &u,
            &[("B", 571.428_571_428_571_4), ("C", 307.692_307_692_307_7)],
            100_000.0,
        )
        .unwrap();
        let w: HashMap<&str, f64> = rows(&over).into_iter().collect();
        assert!((w["B"] + w["C"] - 1.0).abs() < 1e-9);
        assert!((w["B"] / w["C"] - 2.0).abs() < 1e-9);
        assert_eq!(w["A"], 0.0);
    }

    // ---- through the engine -------------------------------------------------------

    fn cfg(cap: Option<u32>) -> PortfolioConfig {
        PortfolioConfig {
            starting_cash: 100_000.0,
            fee_bps: 5.0,
            slippage_bps: 5.0,
            max_gross: 1.0,
            allow_short: false,
            min_trade_pct: 0.005,
            monthly_target: 0.1,
            max_trades_per_week: cap,
        }
    }

    /// Mon–Fri sessions from Monday 2024-01-01, epoch millis.
    fn weekdays(n: usize) -> Vec<i64> {
        let start = chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        start
            .iter_days()
            .filter(|d| d.weekday().num_days_from_monday() < 5)
            .take(n)
            .map(|d| d.and_hms_opt(5, 0, 0).unwrap().and_utc().timestamp_millis())
            .collect()
    }

    fn on_days(sym: &str, days: &[i64], closes: &[f64], volume: f64) -> Vec<Bar> {
        days.iter()
            .zip(closes)
            .enumerate()
            .map(|(i, (&ts, &c))| {
                let o = if i == 0 { c } else { closes[i - 1] * 1.001 };
                Bar {
                    symbol: Symbol::from(sym),
                    ts,
                    open: o,
                    high: o.max(c),
                    low: o.min(c),
                    close: c,
                    volume,
                }
            })
            .collect()
    }

    /// 14 names plus SPY over `n` weekdays. Drifts differ so ranks change; volumes
    /// differ so a liquidity floor bites; `L13` lists 150 sessions late; SPY slides
    /// for a stretch in the middle so its regime average turns risk-off.
    fn synthetic(n: usize) -> HashMap<Symbol, Vec<Bar>> {
        let days = weekdays(n);
        let mut series = Vec::new();
        for k in 0..14u64 {
            // Drift flips sign halfway, so leaders change over the run.
            let half = walk(k, n / 2, (k as f64 - 6.5) * 0.0007, 0.04);
            let mut closes = half.clone();
            let last = *closes.last().unwrap();
            for (i, c) in walk(k + 100, n - n / 2, (6.5 - k as f64) * 0.0006, 0.04)
                .into_iter()
                .enumerate()
            {
                if i > 0 {
                    closes.push(last * c / 100.0);
                } else {
                    closes.push(last);
                }
            }
            // $10M to $140M a day at a price near 100.
            let volume = 100_000.0 * (k as f64 + 1.0);
            let (sym, from) = if k == 13 {
                ("L13".to_string(), 150)
            } else {
                (format!("S{k:02}"), 0)
            };
            series.push(on_days(&sym, &days[from..], &closes[..n - from], volume));
        }
        let spy: Vec<f64> = (0..n)
            .map(|i| {
                let i = i as f64;
                let slide = if (200.0..280.0).contains(&i) {
                    (i - 200.0) * 1.5
                } else if i >= 280.0 {
                    120.0 - (i - 280.0) * 1.0
                } else {
                    0.0
                };
                400.0 + i * 0.3 + (i * 0.4).sin() * 3.0 - slide.max(0.0)
            })
            .collect();
        series.push(on_days("SPY", &days, &spy, 5_000_000.0));
        universe(series)
    }

    #[test]
    fn with_the_guards_off_it_is_momentum_rotation_day_for_day() {
        let u = synthetic(420);
        let base = strat(3, 5);
        let sets = [
            MomentumGuard {
                lookback: 20,
                skip: 2,
                rebalance_days: 5,
                ..base.clone()
            },
            MomentumGuard {
                lookback: 40,
                skip: 5,
                top_n: 5,
                hold_rank: 8,
                rebalance_days: 5,
                offset: 2,
                regime_sma: 50,
                min_dollar_volume_m: 20.0,
                ..base.clone()
            },
            MomentumGuard {
                lookback: 60,
                skip: 0,
                top_n: 2,
                hold_rank: 2,
                rebalance_days: 10,
                offset: 7,
                regime_sma: 100,
                min_dollar_volume_m: 50.0,
                ..base.clone()
            },
        ];
        let mut saw_risk_off = false;
        let mut saw_late = false;
        for g in &sets {
            assert!(!g.blend && g.trend_sma == 0 && g.risk_days == 0);
            let r = rotation_twin(g);
            let a = run_portfolio(&u, g, &cfg(None), Window::Days(300), None);
            let b = run_portfolio(&u, &r, &cfg(None), Window::Days(300), None);
            assert_eq!(a.days.len(), 300);
            let fills: usize = a.days.iter().map(|d| d.fills.len()).sum();
            assert!(fills > 10, "{g:?} traded only {fills} times");
            for (i, (x, y)) in a.days.iter().zip(&b.days).enumerate() {
                assert_eq!(x, y, "day {i} differs for {g:?}");
            }
            assert_eq!(a.days, b.days);
            assert_eq!(a.trades, b.trades);
            assert_eq!(a.metrics, b.metrics);
            saw_risk_off |= a.days.iter().any(|d| {
                d.fills
                    .iter()
                    .any(|f| f.reason.starts_with("exit: risk-off"))
            });
            saw_late |= a
                .days
                .iter()
                .any(|d| d.fills.iter().any(|f| f.symbol == "L13"));
        }
        assert!(saw_risk_off, "the SPY slide turned the regime filter off");
        assert!(saw_late, "the late listing was traded in some run");
    }

    /// Delegates to the real strategy and records any bar it is shown after `ctx.ts`.
    struct Watch {
        inner: MomentumGuard,
        late: Mutex<Vec<String>>,
    }

    impl PortfolioStrategy for Watch {
        fn id(&self) -> &'static str {
            self.inner.id()
        }
        fn lookback(&self) -> usize {
            self.inner.lookback()
        }
        fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
            for (sym, bars) in ctx.bars.iter() {
                if let Some(b) = bars.iter().find(|b| b.ts > ctx.ts) {
                    self.late.lock().unwrap().push(format!("{sym} {}", b.ts));
                }
            }
            self.inner.targets(ctx)
        }
    }

    #[test]
    fn signal_checks_stay_under_ten_trades_a_week_and_never_look_ahead() {
        let u = synthetic(620);
        let w = Watch {
            inner: MomentumGuard {
                blend: true,
                rebalance_days: 20,
                risk_days: 5,
                trend_sma: 20,
                regime_sma: 50,
                min_dollar_volume_m: 20.0,
                ..strat(5, 5)
            },
            late: Mutex::new(Vec::new()),
        };
        let run = run_portfolio(&u, &w, &cfg(Some(10)), Window::Days(340), None);
        assert!(
            w.late.lock().unwrap().is_empty(),
            "{:?}",
            w.late.lock().unwrap()
        );
        let all_fills = || run.days.iter().flat_map(|d| &d.fills);
        assert!(all_fills().count() > 20, "the strategy traded");
        assert!(
            all_fills().any(|f| f.reason.ends_with("(signal check)")),
            "a signal check sold something"
        );
        assert!(
            all_fills().any(|f| f.reason.ends_with("(refill at a signal check)")),
            "a signal check refilled"
        );
        let dropped: Vec<&String> = run
            .days
            .iter()
            .flat_map(|d| &d.notes)
            .filter(|n| n.starts_with("weekly trade cap"))
            .collect();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert!(run.metrics.max_trades_in_week <= 10);
        assert!(run.metrics.max_trades_in_week > 0);
        for d in &run.days {
            assert!(d.positions.len() <= 5, "never more than top_n");
            let marked: f64 = d.positions.iter().map(|p| p.qty * p.price).sum();
            assert!((d.equity - d.cash - marked).abs() < 1e-6 * d.equity);
        }
    }
}
