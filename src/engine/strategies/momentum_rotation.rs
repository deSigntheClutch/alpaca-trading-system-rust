//! `momentum_rotation` (#119): a slow, low-turnover momentum book. Every
//! `rebalance_days` sessions it ranks the eligible names by `lookback`-session
//! momentum (skipping the last `skip` sessions), buys into the top `top_n`, and then
//! **keeps** a name while it stays in the top `hold_rank` with positive momentum
//! (the hold band), instead of re-buying the exact top N each time. A kept position
//! keeps its current weight: winners are allowed to grow, and a rebalance that
//! changes nothing trades nothing.
//!
//! Fixed constants, documented here and not tunable on purpose (fewer knobs, fewer
//! ways to overfit):
//! - `REGIME_SYMBOL = "SPY"`: the regime filter's index. When `regime_sma > 0` the
//!   run must include it (`required_symbols`), and a close below its own
//!   `regime_sma`-day average sells everything (risk-off).
//! - `ADV_DAYS = 20`: the window of the mean daily dollar volume liquidity filter.
//! - `MAX_DAILY_RATIO = 2.0`: a close-to-close ratio above 2.0 or below 0.5 inside the
//!   momentum window makes the name ineligible. Such days are vendor artefacts
//!   (unadjusted splits, ticker reuse) or one-day events (a buyout pop), not a trend.
//!
//! SPY is ranked like any other symbol in the list; nothing excludes it.
//!
//! Gross budget: the book is sized inside `min(1, max_gross)` of the run
//! (`StrategyContext::max_gross`). With the usual `max_gross >= 1` that is 100%: a
//! new position is 1/top_n of equity. With `max_gross` below 1 everything shrinks
//! with it (a new position is max_gross/top_n), so the engine never has to scale the
//! whole book, kept names included, down to the cap. Kept names that drift above the
//! budget together are still scaled back to it: that is the cap doing its job.
//!
//! Survivorship: the universe is today's list of stored symbols, so names that died
//! during the window are missing and the result reads better than reality would.

use std::collections::{HashMap, HashSet};

use crate::domain::portfolio::StrategySpec;
use crate::domain::types::{Bar, Symbol};
use crate::traits::{PortfolioStrategy, StrategyContext, Target};

use super::{count, param, sorted};

pub const ID: &str = "momentum_rotation";
/// The regime filter's index.
pub const REGIME_SYMBOL: &str = "SPY";
/// Sessions in the mean daily dollar volume.
pub const ADV_DAYS: usize = 20;
/// Largest believable close-to-close move inside the momentum window, as a ratio.
pub const MAX_DAILY_RATIO: f64 = 2.0;

const DAY_MS: f64 = 86_400_000.0;

pub fn spec() -> StrategySpec {
    StrategySpec {
        id: ID.into(),
        name: "Momentum rotation (weekly, hold band)".into(),
        description: "Every few sessions, rank liquid names by skip-adjusted momentum, buy the top N, and keep a holding while it stays inside a wider hold band with positive momentum, going to cash when SPY is below its long average.".into(),
        steps: vec![
            "每隔 rebalance_days 个交易日的收盘做一次决定（offset 是从第几天开始数）；其他日子什么都不做。决定的单子第二天开盘成交。".into(),
            "先看大盘：regime_sma > 0 时，SPY 收盘价低于它自己最近 regime_sma 天的均线就算熊市，全部卖出拿现金，不开新仓。".into(),
            "筛出能参与排名的票：今天有行情；有 lookback + skip + 1 根连续的日线；最近 20 天日均成交额 ≥ min_dollar_volume_m 百万美元；回看窗口里没有单日涨超 100% 或跌超 50% 的异常日（多半是数据或公司行为造成的假信号）。".into(),
            "算动量并排名：跳过最近 skip 天，用 skip 天前的收盘价 ÷ 再往前 lookback 天的收盘价 − 1，从高到低排。".into(),
            "已有持仓：排名还在前 hold_rank 名之内且动量为正，就继续拿着，仓位不动（让赢家自己长大）；否则卖出。".into(),
            "空出来的位置：按排名从高到低买入还没持有、动量为正的票，直到持仓数达到 top_n。每个新仓位 = 净值的 1/top_n；现金不够就把可用现金平分。".into(),
            "最多持有 top_n ≤ 5 只，一次调仓最多 5 卖 5 买，所以每周不超过 10 笔成交。".into(),
        ],
        reason_help: "buy: mom(252,21) +85.2%, rank 1/183 的意思是：按 252 天回看、跳过最近 21 天算出的动量是 +85.2%，在 183 只合格的票里排第 1。hold 表示继续持有；exit 后面写的是卖出原因（排名掉出 hold_rank、动量不为正、不再合格、或大盘转熊）。".into(),
        // Defaults are the parameters frozen on 2018-2025 data in
        // docs/research/momentum-rotation-2026.md, so choosing this strategy on the page
        // and pressing Run reproduces the documented run instead of some other variant.
        params: vec![
            param("lookback", "Lookback (sessions)", 252.0, (20.0, 504.0), true, "252 ≈ twelve months, 126 ≈ six."),
            param("skip", "Skip most recent (sessions)", 21.0, (0.0, 63.0), true, "Leave out the last month: short-term moves tend to reverse."),
            param("top_n", "Hold at most N", 3.0, (1.0, 5.0), true, "New positions are 1/N of equity each."),
            param("hold_rank", "Keep while rank ≤", 9.0, (1.0, 100.0), true, "The hold band: a holding is sold only when it falls below this rank. Must be ≥ top_n."),
            param("rebalance_days", "Decide every (sessions)", 5.0, (1.0, 63.0), true, "5 ≈ weekly."),
            param("offset", "Offset (sessions)", 0.0, (0.0, 62.0), true, "Which session of each cycle decides; must be below rebalance_days."),
            param("regime_sma", "SPY regime average (sessions)", 0.0, (0.0, 300.0), true, "Risk-off below SPY's N-day average, e.g. 200. 0 = off (and SPY is not required)."),
            param("min_dollar_volume_m", "Min daily dollar volume ($M)", 20.0, (0.0, 10_000.0), false, "Mean close × volume over the last 20 sessions. 0 = off."),
        ],
    }
}

#[derive(Debug, Clone)]
pub struct MomentumRotation {
    pub lookback: usize,
    pub skip: usize,
    pub top_n: usize,
    pub hold_rank: usize,
    pub rebalance_days: usize,
    pub offset: usize,
    pub regime_sma: usize,
    pub min_dollar_volume_m: f64,
}

impl MomentumRotation {
    /// From filled params (ranges already checked). Refuses the combinations a range
    /// cannot express.
    pub fn from_params(p: &HashMap<String, f64>) -> Result<Self, String> {
        let s = Self {
            lookback: count(p, "lookback"),
            skip: count(p, "skip"),
            top_n: count(p, "top_n"),
            hold_rank: count(p, "hold_rank"),
            rebalance_days: count(p, "rebalance_days"),
            offset: count(p, "offset"),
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
        Ok(s)
    }

    /// Bars in the momentum window: `lookback` back from `skip` sessions ago, both ends.
    fn need(&self) -> usize {
        self.lookback + self.skip + 1
    }

    /// The symbol's momentum if it is eligible today, else `None`. `bars` is the
    /// context slice, oldest first, all `ts <= today`.
    fn score(&self, bars: &[Bar], today: i64) -> Option<f64> {
        // (a) fresh
        if bars.last()?.ts != today {
            return None;
        }
        // (b) enough history
        let need = self.need();
        if bars.len() < need {
            return None;
        }
        let window = &bars[bars.len() - need..];
        // (c) contiguous: the window spans about as many calendar days as sessions
        //     should; a longer span is a long halt or a reused ticker.
        let span_days = (today - window[0].ts) as f64 / DAY_MS;
        if span_days > (self.lookback + self.skip) as f64 * 1.6 + 10.0 {
            return None;
        }
        // (d) no implausible one-day move
        let plausible = window.windows(2).all(|w| {
            w[0].close > 0.0 && {
                let r = w[1].close / w[0].close;
                (1.0 / MAX_DAILY_RATIO..=MAX_DAILY_RATIO).contains(&r)
            }
        });
        if !plausible {
            return None;
        }
        // (e) liquid enough
        if self.min_dollar_volume_m > 0.0 {
            let recent = &bars[bars.len().saturating_sub(ADV_DAYS)..];
            let adv = recent.iter().map(|b| b.close * b.volume).sum::<f64>() / recent.len() as f64;
            if adv < self.min_dollar_volume_m * 1e6 {
                return None;
            }
        }
        // (f) a usable number
        let then = window[0].close;
        let momentum = window[self.lookback].close / then - 1.0;
        (then > 0.0 && momentum.is_finite()).then_some(momentum)
    }

    /// Risk-on unless the filter is on and SPY is missing, stale, short of history or
    /// not above its own `regime_sma`-day average. Missing data counts as risk-off.
    fn risk_on(&self, ctx: &StrategyContext) -> bool {
        let n = self.regime_sma;
        if n == 0 {
            return true;
        }
        let Some(spy) = ctx.bars.get(&Symbol::from(REGIME_SYMBOL)) else {
            return false;
        };
        match spy.last() {
            Some(last) if last.ts == ctx.ts && spy.len() >= n => {
                let avg = spy[spy.len() - n..].iter().map(|b| b.close).sum::<f64>() / n as f64;
                last.close > avg
            }
            _ => false,
        }
    }

    fn mom(&self, m: f64) -> String {
        format!("mom({},{}) {:+.1}%", self.lookback, self.skip, m * 100.0)
    }
}

fn target(symbol: &Symbol, weight: f64, reason: String) -> Target {
    Target {
        symbol: symbol.clone(),
        weight,
        reason,
    }
}

impl PortfolioStrategy for MomentumRotation {
    fn id(&self) -> &'static str {
        ID
    }

    fn lookback(&self) -> usize {
        self.need().max(self.regime_sma).max(ADV_DAYS)
    }

    fn required_symbols(&self) -> Vec<Symbol> {
        if self.regime_sma > 0 {
            vec![Symbol::from(REGIME_SYMBOL)]
        } else {
            Vec::new()
        }
    }

    fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
        if ctx.day_index % self.rebalance_days != self.offset {
            return None;
        }
        if ctx.equity <= 0.0 {
            return None; // weights of nothing; the engine places no orders either
        }

        // Rank: best first, ties by name (stable sort over name-sorted input).
        let mut ranked: Vec<(&Symbol, f64)> = sorted(ctx.bars)
            .into_iter()
            .filter_map(|(sym, bars)| self.score(bars, ctx.ts).map(|m| (sym, m)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        let total = ranked.len();
        let rank_of: HashMap<&Symbol, (usize, f64)> = ranked
            .iter()
            .enumerate()
            .map(|(i, (s, m))| (*s, (i + 1, *m)))
            .collect();

        // Held longs we can see, by name, with their current weight.
        let mut held: Vec<(&Symbol, &[Bar], f64)> = ctx
            .positions
            .iter()
            .filter(|(_, q)| **q > 0.0)
            .filter_map(|(sym, q)| {
                let bars = *ctx.bars.get(sym)?;
                let close = bars.last()?.close;
                Some((sym, bars, q * close / ctx.equity))
            })
            .collect();
        held.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));

        if !self.risk_on(ctx) {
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
            match rank_of.get(sym) {
                None => exits.push(target(
                    sym,
                    0.0,
                    "exit: no longer eligible (history, liquidity or data check)".into(),
                )),
                Some(&(_, m)) if m <= 0.0 => exits.push(target(
                    sym,
                    0.0,
                    format!("exit: momentum {:.1}% is not positive", m * 100.0),
                )),
                Some(&(r, _)) if r > self.hold_rank => exits.push(target(
                    sym,
                    0.0,
                    format!(
                        "exit: rank {r}/{total} is below the hold line {}",
                        self.hold_rank
                    ),
                )),
                Some(&(r, m)) => kept.push(target(
                    sym,
                    *cur_w,
                    format!(
                        "hold: {}, rank {r}/{total} (hold while <= {})",
                        self.mom(m),
                        self.hold_rank
                    ),
                )),
            }
        }

        // The book's budget: 100% of equity, or less when the run caps gross below
        // that. Sizing inside it keeps the engine from scaling the whole book (kept
        // names included) down to the cap.
        let budget = ctx.max_gross.clamp(0.0, 1.0);
        // Kept names keep their weight (no re-equalising); only kept names that
        // drifted over the budget are scaled back to it.
        let kept_sum: f64 = kept.iter().map(|t| t.weight).sum();
        if kept_sum > budget {
            for t in kept.iter_mut() {
                t.weight *= budget / kept_sum;
            }
        }
        let free = (budget - kept_sum.min(budget)).max(0.0);

        let held_names: HashSet<&Symbol> = held.iter().map(|(s, _, _)| *s).collect();
        let slots = self.top_n.saturating_sub(kept.len());
        let picks: Vec<(usize, &Symbol, f64)> = ranked
            .iter()
            .enumerate()
            .filter(|(_, (s, m))| *m > 0.0 && !held_names.contains(s))
            .take(slots)
            .map(|(i, (s, m))| (i + 1, *s, *m))
            .collect();
        let entry_w = if picks.is_empty() {
            0.0
        } else {
            (budget / self.top_n as f64).min(free / picks.len() as f64)
        };
        let entries = picks.into_iter().map(|(r, sym, m)| {
            target(
                sym,
                entry_w,
                format!("buy: {}, rank {r}/{total}", self.mom(m)),
            )
        });

        Some(exits.into_iter().chain(entries).chain(kept).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::backtest::Window;
    use crate::engine::portfolio::{run_portfolio, PortfolioConfig};
    use crate::engine::strategies::build;
    use chrono::Datelike;
    use std::sync::Mutex;

    const DAY: i64 = 86_400_000;

    /// lookback 4, skip 1 → window of 6 bars; momentum = close[n-2] / close[n-6] − 1.
    fn strat(top_n: usize, hold_rank: usize) -> MomentumRotation {
        MomentumRotation {
            lookback: 4,
            skip: 1,
            top_n,
            hold_rank,
            rebalance_days: 1,
            offset: 0,
            regime_sma: 0,
            min_dollar_volume_m: 0.0,
        }
    }

    /// Bars on days 0.. with these closes (open = close) and volume.
    fn bars_vol(sym: &str, closes: &[f64], volume: f64) -> Vec<Bar> {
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
                volume,
            })
            .collect()
    }

    /// Six bars whose momentum (lookback 4, skip 1) is `m`; the last close equals
    /// the one before it, so the skip day changes nothing.
    fn trend(sym: &str, m: f64) -> Vec<Bar> {
        let x = 100.0 * (1.0 + m);
        bars_vol(sym, &[100.0, 100.0, 100.0, 100.0, x, x], 1.0)
    }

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

    fn run(
        s: &MomentumRotation,
        u: &HashMap<Symbol, Vec<Bar>>,
        positions: &[(&str, f64)],
        equity: f64,
    ) -> Option<Vec<Target>> {
        let bars = view(u);
        let positions: HashMap<Symbol, f64> = positions
            .iter()
            .map(|(s, q)| (Symbol::from(*s), *q))
            .collect();
        s.targets(&StrategyContext {
            ts: TODAY,
            bars: &bars,
            positions: &positions,
            equity,
            day_index: 0,
            max_gross: 1.0,
        })
    }

    fn rows(book: &[Target]) -> Vec<(&str, f64)> {
        book.iter().map(|t| (t.symbol.as_str(), t.weight)).collect()
    }

    /// Same symbols in the same order, weights equal to 1e-12.
    fn assert_rows(book: &[Target], want: &[(&str, f64)]) {
        let got = rows(book);
        let same = got.len() == want.len()
            && got
                .iter()
                .zip(want)
                .all(|(g, w)| g.0 == w.0 && (g.1 - w.1).abs() < 1e-12);
        assert!(same, "got {got:?}, want {want:?}");
    }

    fn reason<'a>(book: &'a [Target], sym: &str) -> &'a str {
        &book
            .iter()
            .find(|t| t.symbol.as_str() == sym)
            .unwrap()
            .reason
    }

    fn abcd() -> HashMap<Symbol, Vec<Bar>> {
        universe(vec![
            trend("A", 0.5),
            trend("B", 0.2),
            trend("C", 0.1),
            trend("D", -0.1),
        ])
    }

    #[test]
    fn ranks_buys_the_top_n_with_readable_reasons() {
        let book = run(&strat(2, 2), &abcd(), &[], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.5), ("B", 0.5)]);
        assert_eq!(reason(&book, "A"), "buy: mom(4,1) +50.0%, rank 1/4");
        assert_eq!(reason(&book, "B"), "buy: mom(4,1) +20.0%, rank 2/4");
    }

    #[test]
    fn ties_rank_by_name() {
        let u = universe(vec![trend("Z", 0.2), trend("M", 0.2)]);
        let book = run(&strat(1, 1), &u, &[], 1.0).unwrap();
        assert_eq!(rows(&book), [("M", 1.0)]);
    }

    #[test]
    fn the_hold_band_keeps_a_name_inside_it_and_sells_it_beyond() {
        // C is rank 3 of 4. 100 shares at 110 of 100k equity = 11%.
        let held = [("C", 100.0)];
        let kept = run(&strat(2, 3), &abcd(), &held, 100_000.0).unwrap();
        assert_rows(&kept, &[("A", 0.5), ("C", 0.11)]);
        assert_eq!(
            reason(&kept, "C"),
            "hold: mom(4,1) +10.0%, rank 3/4 (hold while <= 3)"
        );

        let sold = run(&strat(2, 2), &abcd(), &held, 100_000.0).unwrap();
        assert_eq!(rows(&sold), [("C", 0.0), ("A", 0.5), ("B", 0.5)]);
        assert_eq!(
            reason(&sold, "C"),
            "exit: rank 3/4 is below the hold line 2"
        );
    }

    #[test]
    fn exits_on_non_positive_momentum_and_on_ineligibility() {
        let mut u = abcd();
        // J: a 2.5x day inside the window: ineligible.
        u.insert(
            Symbol::from("J"),
            bars_vol("J", &[100.0, 100.0, 250.0, 250.0, 260.0, 260.0], 1.0),
        );
        let book = run(&strat(3, 100), &u, &[("D", 10.0), ("J", 10.0)], 100_000.0).unwrap();
        assert_eq!(reason(&book, "D"), "exit: momentum -10.0% is not positive");
        assert_eq!(
            reason(&book, "J"),
            "exit: no longer eligible (history, liquidity or data check)"
        );
        // Exits first, then entries by rank; D is never bought.
        assert_eq!(
            rows(&book),
            [
                ("D", 0.0),
                ("J", 0.0),
                ("A", 1.0 / 3.0),
                ("B", 1.0 / 3.0),
                ("C", 1.0 / 3.0)
            ]
        );
    }

    #[test]
    fn a_held_name_without_a_bar_today_is_kept() {
        let mut u = abcd();
        let mut stale = trend("S", 0.3);
        stale.pop(); // last bar is day 4
        u.insert(Symbol::from("S"), stale);
        let book = run(&strat(2, 2), &u, &[("S", 100.0)], 100_000.0).unwrap();
        // S: 100 × 130 / 100k = 13%, kept; one slot left for A.
        assert_rows(&book, &[("A", 0.5), ("S", 0.13)]);
        assert_eq!(reason(&book, "S"), "hold: no bar today");
    }

    #[test]
    fn entries_get_one_over_n_or_an_equal_share_of_what_is_free() {
        let u = universe(vec![
            trend("A", 0.5),
            trend("B", 0.4),
            trend("C", 0.3),
            trend("D", 0.2),
        ]);
        // B 60%, C 30% kept as they are; 10% free for one entry (less than 1/3).
        let book = run(
            &strat(3, 4),
            &u,
            &[("B", 428.571_428_571_428_6), ("C", 230.769_230_769_230_8)],
            100_000.0,
        )
        .unwrap();
        let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
        assert!((w["B"] - 0.6).abs() < 1e-9 && (w["C"] - 0.3).abs() < 1e-9);
        assert!((w["A"] - 0.1).abs() < 1e-9, "min(1/3, 0.1 / 1)");
        assert_eq!(book.len(), 3);

        // Kept weights over 100% are scaled back to it; nothing is left for entries.
        let over = run(
            &strat(3, 4),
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

    #[test]
    fn risk_off_sells_everything_and_buys_nothing() {
        let s = MomentumRotation {
            regime_sma: 3,
            ..strat(2, 2)
        };
        let mut u = abcd();
        u.insert(
            Symbol::from("SPY"),
            bars_vol("SPY", &[400.0, 400.0, 400.0, 400.0, 400.0, 390.0], 1.0),
        );
        let book = run(&s, &u, &[("A", 10.0), ("B", 10.0)], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("A", 0.0), ("B", 0.0)]);
        assert_eq!(
            reason(&book, "A"),
            "exit: risk-off, SPY below its 3-day average"
        );
        assert_eq!(run(&s, &u, &[], 100_000.0), Some(vec![]), "flat stays flat");

        // SPY above its average: risk-on, the book buys.
        u.insert(
            Symbol::from("SPY"),
            bars_vol("SPY", &[400.0, 400.0, 400.0, 400.0, 400.0, 410.0], 1.0),
        );
        assert!(!run(&s, &u, &[], 100_000.0).unwrap().is_empty());
        // SPY stale or missing: risk-off.
        let mut stale = u.clone();
        stale.get_mut(&Symbol::from("SPY")).unwrap().pop();
        assert_eq!(run(&s, &stale, &[], 100_000.0), Some(vec![]));
        let mut missing = u.clone();
        missing.remove(&Symbol::from("SPY"));
        assert_eq!(run(&s, &missing, &[], 100_000.0), Some(vec![]));
    }

    #[test]
    fn regime_off_needs_no_spy_and_lookback_covers_every_window() {
        let s = strat(2, 2);
        assert!(s.required_symbols().is_empty());
        assert!(
            !run(&s, &abcd(), &[], 1.0).unwrap().is_empty(),
            "no SPY needed"
        );
        assert_eq!(s.lookback(), ADV_DAYS, "max(6, 0, 20)");
        let on = MomentumRotation {
            regime_sma: 200,
            ..s.clone()
        };
        assert_eq!(on.required_symbols(), [Symbol::from("SPY")]);
        assert_eq!(on.lookback(), 200);
        let long = MomentumRotation {
            lookback: 126,
            skip: 21,
            regime_sma: 100,
            ..s
        };
        assert_eq!(long.lookback(), 148);
    }

    #[test]
    fn each_eligibility_filter() {
        let s = strat(1, 1);
        let ok = trend("X", 0.2);
        assert!((s.score(&ok, TODAY).unwrap() - 0.2).abs() < 1e-12);
        // Stale: the last bar is not today.
        assert_eq!(s.score(&ok[..5], TODAY), None);
        // Short history: 5 bars, the window needs 6.
        assert_eq!(s.score(&ok[1..], TODAY), None);
        // Gap: the window's first bar is 30 days back; (4 + 1) · 1.6 + 10 = 18 allowed.
        let mut gap = ok.clone();
        gap[0].ts = TODAY - 30 * DAY;
        assert_eq!(s.score(&gap, TODAY), None);
        gap[0].ts = TODAY - 18 * DAY;
        assert!(s.score(&gap, TODAY).is_some(), "18 days is on the line");
        // Jump ratio: a 2.5x day (or a 60% drop) is out; exactly 2x is in.
        let jump = bars_vol("X", &[100.0, 250.0, 250.0, 250.0, 260.0, 260.0], 1.0);
        assert_eq!(s.score(&jump, TODAY), None);
        let drop = bars_vol("X", &[100.0, 40.0, 40.0, 40.0, 60.0, 60.0], 1.0);
        assert_eq!(s.score(&drop, TODAY), None);
        let double = bars_vol("X", &[100.0, 200.0, 200.0, 200.0, 210.0, 210.0], 1.0);
        assert!(s.score(&double, TODAY).is_some());
        // Dollar volume: 100 × 5,000 = $0.5M a day, below a $1M floor; 20,000 passes.
        let liquid = MomentumRotation {
            min_dollar_volume_m: 1.0,
            ..s
        };
        let thin = bars_vol("X", &[100.0; 6], 5_000.0);
        assert_eq!(liquid.score(&thin, TODAY), None);
        let thick = bars_vol("X", &[100.0; 6], 20_000.0);
        assert_eq!(liquid.score(&thick, TODAY), Some(0.0));
        // Momentum 0 is eligible (ranked) but never bought.
        let u = universe(vec![bars_vol("F", &[100.0; 6], 1.0)]);
        assert_eq!(run(&strat(1, 1), &u, &[], 1.0), Some(vec![]));
    }

    #[test]
    fn offset_picks_the_decision_day() {
        let s = MomentumRotation {
            rebalance_days: 5,
            offset: 2,
            ..strat(2, 2)
        };
        let u = abcd();
        let bars = view(&u);
        let positions = HashMap::new();
        let decides = |day_index| {
            s.targets(&StrategyContext {
                ts: TODAY,
                bars: &bars,
                positions: &positions,
                equity: 1.0,
                day_index,
                max_gross: 1.0,
            })
            .is_some()
        };
        assert!(decides(2) && decides(7) && decides(12));
        assert!(!decides(0) && !decides(5) && !decides(3));
    }

    #[test]
    fn build_refuses_a_band_inside_top_n_and_an_offset_past_the_cycle() {
        let p = |kv: &[(&str, f64)]| -> HashMap<String, f64> {
            kv.iter().map(|(k, v)| (k.to_string(), *v)).collect()
        };
        let err = build(ID, &p(&[("hold_rank", 3.0), ("top_n", 5.0)]))
            .err()
            .unwrap();
        assert!(err.contains("hold_rank must be at least top_n"), "{err}");
        let err = build(ID, &p(&[("offset", 5.0), ("rebalance_days", 5.0)]))
            .err()
            .unwrap();
        assert!(
            err.contains("offset must be less than rebalance_days"),
            "{err}"
        );
        assert!(build(ID, &p(&[("top_n", 6.0)])).is_err(), "top_n ≤ 5");
        let (s, filled) = build(ID, &HashMap::new()).unwrap();
        assert_eq!(s.id(), ID);
        // The defaults are the frozen parameters: 12-1 momentum, top 3, hold to rank 9,
        // no regime filter (so no SPY requirement).
        assert_eq!(
            (filled["lookback"], filled["skip"], filled["top_n"]),
            (252.0, 21.0, 3.0)
        );
        assert_eq!((filled["hold_rank"], filled["regime_sma"]), (9.0, 0.0));
        assert_eq!(s.lookback(), 274, "max(252 + 21 + 1, 0, 20)");
        assert!(s.required_symbols().is_empty());
        let (s, _) = build(ID, &p(&[("regime_sma", 200.0)])).unwrap();
        assert_eq!(s.required_symbols(), [Symbol::from("SPY")]);
    }

    #[test]
    fn momentum_skips_the_last_skip_sessions() {
        // K: +50% over the lookback, then a 40% drop on the skipped day. With skip 1
        // the drop is left out: mom = 150 / 100 − 1 = +50%, ahead of a steady +20%.
        // Measured from the last bar instead it would be −10%.
        let u = universe(vec![
            bars_vol("K", &[100.0, 100.0, 100.0, 100.0, 150.0, 90.0], 1.0),
            trend("B", 0.2),
        ]);
        let book = run(&strat(1, 1), &u, &[], 100_000.0).unwrap();
        assert_eq!(rows(&book), [("K", 1.0)]);
        assert_eq!(reason(&book, "K"), "buy: mom(4,1) +50.0%, rank 1/2");
    }

    #[test]
    fn a_stale_series_with_enough_history_is_not_ranked() {
        // Six bars on days −1..4: long enough for the window, but no bar today (day 5).
        let mut stale = trend("X", 0.2);
        for b in stale.iter_mut() {
            b.ts -= DAY;
        }
        assert_eq!(stale.len(), strat(1, 1).need());
        assert_eq!(strat(1, 1).score(&stale, TODAY), None);
    }

    #[test]
    fn a_held_name_is_not_bought_again() {
        // A (rank 1) is held and kept; the one free slot goes to B, not to A again.
        let book = run(&strat(2, 2), &abcd(), &[("A", 100.0)], 100_000.0).unwrap();
        // A: 100 × 150 / 100k = 15%.
        assert_rows(&book, &[("B", 0.5), ("A", 0.15)]);
        assert!(reason(&book, "A").starts_with("hold: "));
    }

    #[test]
    fn non_positive_momentum_is_the_exit_reason_even_when_the_rank_also_fails() {
        // D: −10% and rank 4/4 under hold_rank 1. Momentum is checked first.
        let book = run(&strat(1, 1), &abcd(), &[("D", 10.0)], 100_000.0).unwrap();
        assert_eq!(reason(&book, "D"), "exit: momentum -10.0% is not positive");
    }

    #[test]
    fn spy_stale_or_short_of_history_is_risk_off() {
        let s = MomentumRotation {
            regime_sma: 3,
            ..strat(2, 2)
        };
        let mut u = abcd();
        // Stale but above its average (420 > 406.7): only freshness makes it risk-off.
        u.insert(
            Symbol::from("SPY"),
            bars_vol("SPY", &[400.0, 400.0, 400.0, 400.0, 420.0], 1.0),
        );
        assert_eq!(run(&s, &u, &[], 100_000.0), Some(vec![]));
        // Fresh and rising, but 2 bars for a 3-day average.
        let mut short = bars_vol("SPY", &[400.0, 400.0, 400.0, 400.0, 400.0, 410.0], 1.0);
        short.drain(..4);
        u.insert(Symbol::from("SPY"), short);
        assert_eq!(run(&s, &u, &[], 100_000.0), Some(vec![]));
    }

    #[test]
    fn the_jump_check_reads_the_window_and_dollar_volume_the_last_20_sessions() {
        let s = strat(1, 1);
        let today = 29 * DAY;
        // A 3x day long before the 6-bar window does not disqualify the name.
        let mut closes = vec![100.0; 5];
        closes.extend([300.0; 19]);
        closes.extend([300.0, 300.0, 300.0, 300.0, 360.0, 360.0]);
        let old_jump = bars_vol("X", &closes, 1.0);
        assert!((s.score(&old_jump, today).unwrap() - 0.2).abs() < 1e-12);

        // $1M floor at a price of 100 → 10,000 shares a day over the last 20.
        let liquid = MomentumRotation {
            min_dollar_volume_m: 1.0,
            ..s
        };
        let with_volume = |vol: &dyn Fn(usize) -> f64| {
            let mut b = bars_vol("X", &[100.0; 30], 0.0);
            for (i, bar) in b.iter_mut().enumerate() {
                bar.volume = vol(i);
            }
            b
        };
        // Heavy early, thin in the last 20: excluded (all 30 would average $3.4M).
        let faded = with_volume(&|i| if i < 10 { 100_000.0 } else { 1_000.0 });
        assert_eq!(liquid.score(&faded, today), None);
        // Thin, then heavy only in the 6-bar window: the last 20 average $0.67M.
        let spike = with_volume(&|i| if i >= 24 { 20_000.0 } else { 1_000.0 });
        assert_eq!(liquid.score(&spike, today), None);
        // Heavy throughout the last 20: in.
        let steady = with_volume(&|i| if i >= 10 { 20_000.0 } else { 0.0 });
        assert_eq!(liquid.score(&steady, today), Some(0.0));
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

    fn on_days(sym: &str, days: &[i64], closes: impl Fn(usize) -> f64) -> Vec<Bar> {
        days.iter()
            .enumerate()
            .map(|(i, &ts)| {
                let c = closes(i);
                let o = if i == 0 { c } else { closes(i - 1) * 1.001 };
                Bar {
                    symbol: Symbol::from(sym),
                    ts,
                    open: o,
                    high: o.max(c),
                    low: o.min(c),
                    close: c,
                    volume: 1_000_000.0,
                }
            })
            .collect()
    }

    #[test]
    fn a_kept_position_is_not_re_equalised_while_prices_drift() {
        let days = weekdays(60);
        let u = universe(vec![
            on_days("A", &days, |i| 100.0 * 1.01f64.powi(i as i32)),
            on_days("B", &days, |i| 50.0 * 1.002f64.powi(i as i32)),
        ]);
        let s = MomentumRotation {
            lookback: 10,
            skip: 2,
            rebalance_days: 5,
            ..strat(2, 2)
        };
        let run = run_portfolio(&u, &s, &cfg(None), Window::Days(30), None);
        let fill_days: Vec<usize> = (0..run.days.len())
            .filter(|&i| !run.days[i].fills.is_empty())
            .collect();
        assert_eq!(fill_days, [1], "bought once, then only held");
        assert_eq!(run.days[1].fills.len(), 2);
        let w = |d: usize, sym: &str| {
            run.days[d]
                .positions
                .iter()
                .find(|p| p.symbol == sym)
                .unwrap()
                .weight
        };
        // mom(10,2) of a 1%-a-day series: 1.01^10 − 1 = +10.5%.
        assert_eq!(
            run.days[0].notes[0],
            "A: 0.0% → 50.0% — buy: mom(10,2) +10.5%, rank 1/2"
        );
        assert!((w(1, "A") - 0.5).abs() < 0.01, "1/top_n each at entry");
        assert!(w(29, "A") > w(29, "B") + 0.05, "the winner grew");
        // A quiet rebalance is one "held:" note.
        let held = &run.days[5].notes;
        assert_eq!(held.len(), 1, "{held:?}");
        assert!(
            held[0].starts_with("held: A — hold: mom(10,2) +"),
            "{held:?}"
        );
    }

    #[test]
    fn under_a_gross_cap_below_one_a_kept_name_is_not_trimmed() {
        // max_gross 0.5. A rises all along (kept); B leads C for 30 sessions, then
        // fades while C takes off, so one rebalance exits B and buys C beside kept A.
        let days = weekdays(80);
        let u = universe(vec![
            on_days("A", &days, |i| 100.0 * 1.01f64.powi(i as i32)),
            on_days("B", &days, |i| {
                let i = i as i32;
                if i < 40 {
                    100.0 * 1.005f64.powi(i)
                } else {
                    100.0 * 1.005f64.powi(40) * 0.99f64.powi(i - 40)
                }
            }),
            on_days("C", &days, |i| {
                let i = i as i32;
                if i < 40 {
                    100.0
                } else {
                    100.0 * 1.015f64.powi(i - 40)
                }
            }),
        ]);
        let s = MomentumRotation {
            lookback: 10,
            skip: 0,
            rebalance_days: 5,
            ..strat(2, 2)
        };
        let c = PortfolioConfig {
            max_gross: 0.5,
            ..cfg(None)
        };
        let run = run_portfolio(&u, &s, &c, Window::Days(60), None);
        // The swap: B out, C in, and kept A left alone (C is sized from the 50%
        // budget, so the book is not scaled down as a whole).
        let swap = run
            .days
            .iter()
            .find(|d| d.fills.iter().any(|f| f.symbol == "C" && f.side == "Buy"))
            .expect("C was bought");
        assert!(swap
            .fills
            .iter()
            .any(|f| f.symbol == "B" && f.side == "Sell"));
        assert!(
            !swap.fills.iter().any(|f| f.symbol == "A"),
            "{:?}",
            swap.fills
        );
        assert!(
            !run.days
                .iter()
                .any(|d| d.notes.iter().any(|n| n.starts_with("gross "))),
            "the strategy never asks for more than max_gross"
        );
    }

    /// Delegates to the real strategy and records any bar it is shown after `ctx.ts`.
    struct Watch {
        inner: MomentumRotation,
        late: Mutex<Vec<String>>,
        decisions: Mutex<usize>,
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
            let out = self.inner.targets(ctx);
            if out.is_some() {
                *self.decisions.lock().unwrap() += 1;
            }
            out
        }
    }

    #[test]
    fn a_twelve_name_universe_respects_the_weekly_cap_and_never_looks_ahead() {
        let days = weekdays(260);
        // Deterministic noise: an LCG, ±2% a day around a per-symbol drift.
        let mut series = Vec::new();
        for k in 0..12u64 {
            let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(k + 1);
            let drift = (k as f64 - 5.5) * 0.0008;
            let mut closes = vec![100.0];
            for _ in 1..days.len() {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let u = (x >> 11) as f64 / (1u64 << 53) as f64; // [0, 1)
                let last = *closes.last().unwrap();
                closes.push(last * (1.0 + drift + (u - 0.5) * 0.04));
            }
            series.push(on_days(&format!("S{k:02}"), &days, |i| closes[i]));
        }
        series.push(on_days("SPY", &days, |i| {
            400.0 + (i as f64 * 0.3).sin() * 20.0 + i as f64 * 0.2
        }));
        let u = universe(series);
        let w = Watch {
            inner: MomentumRotation {
                lookback: 20,
                skip: 2,
                top_n: 5,
                hold_rank: 5,
                rebalance_days: 1, // decide daily so the cap has work to do
                offset: 0,
                regime_sma: 50,
                min_dollar_volume_m: 20.0,
            },
            late: Mutex::new(Vec::new()),
            decisions: Mutex::new(0),
        };
        let run = run_portfolio(&u, &w, &cfg(Some(10)), Window::Days(180), None);
        assert!(
            w.late.lock().unwrap().is_empty(),
            "{:?}",
            w.late.lock().unwrap()
        );
        assert_eq!(*w.decisions.lock().unwrap(), 180);
        let fills: usize = run.days.iter().map(|d| d.fills.len()).sum();
        assert!(fills > 20, "the strategy traded: {fills}");
        let cap_notes = run
            .days
            .iter()
            .flat_map(|d| &d.notes)
            .filter(|n| n.starts_with("weekly trade cap 10:"))
            .count();
        assert!(cap_notes > 0, "deciding daily, the cap had orders to drop");
        assert!(
            run.metrics.max_trades_in_week <= 10,
            "{}",
            run.metrics.max_trades_in_week
        );
        assert!(run.metrics.max_trades_in_week > 0);
        for d in &run.days {
            assert!(d.positions.len() <= 5, "never more than top_n");
            let marked: f64 = d.positions.iter().map(|p| p.qty * p.price).sum();
            assert!((d.equity - d.cash - marked).abs() < 1e-6 * d.equity);
        }
    }
}
