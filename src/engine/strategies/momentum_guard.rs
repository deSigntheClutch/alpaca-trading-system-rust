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
//! - **Volatility target** (`vol_target_pct`, rule V): on a risk-on decision day,
//!   after the rules above, the planned book's annualised volatility over the last
//!   `VOL_WINDOW` daily returns, ending with today's, is replayed from its planned
//!   weights. Let g = `min(1, target / vol)` of the budget. Planned exposure more than
//!   `VOL_BAND` above g: every planned weight is scaled down to it. More than
//!   `VOL_BAND` below: each planned weight is topped up towards it, but never past
//!   one slot (budget / `top_n`) and never past its own share of g; what is still
//!   missing stays in cash. Exits are never touched. 0 = off.
//!
//!   Why today's return is in: the rule is a crash signal, and the decision is made
//!   at today's close, which is known. Leaving it out made the signal a day late.
//!   Why the top-up is capped: an uncapped top-up multiplied every weight by g / S,
//!   so a single qualifying name in a calm market became 100% of the book. Scaling
//!   up should restore positions the rule cut, not concentrate into one name.
//! - **Sleeves** (`sleeves`): only validated here (it must divide
//!   `rebalance_days`). The web handler builds one copy of the strategy per sleeve
//!   with staggered offsets and runs them through `run_portfolio_sleeves`.
//!
//! With `blend = 0`, `trend_sma = 0` and `risk_days = 0` the strategy is
//! `momentum_rotation`, reason text included; the differential test below pins that
//! through the engine. Eligibility, the regime read and the sizing are the same
//! functions (`super::eligible_window`, `super::regime_risk_on`,
//! `super::hold_band_book`), so the two cannot drift apart silently.
//!
//! (`vol_target_pct = 0` and `sleeves = 1` are needed for that too; both are the
//! defaults.)
//!
//! Fixed constants, not tunable on purpose: `HORIZONS = [63, 126, 252]`,
//! `REGIME_SYMBOL = "SPY"`, `ADV_DAYS = 20`, `MAX_DAILY_RATIO = 2.0` (see
//! `momentum_rotation` for why the last three are what they are), `VOL_WINDOW = 20`
//! and `VOL_BAND = 0.15`.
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
/// Rule V: daily book returns in the volatility estimate, the last ending today. They
/// need `VOL_WINDOW + 1` closes per name.
pub const VOL_WINDOW: usize = 20;
/// Rule V: no change while the planned exposure is within ±15% of the target.
pub const VOL_BAND: f64 = 0.15;

pub fn spec() -> StrategySpec {
    StrategySpec {
        id: ID.into(),
        name: "Momentum with two guard signals".into(),
        description: "从选股池里挑最强的几只，配两个下跌信号：每隔几天把池子里的票按涨幅排名，买最靠前的 top_n 只，掉出前 hold_rank 名才换。大盘信号（regime_sma）：SPY 跌破自己的长期均线就全部卖出拿现金。个股信号（trend_sma）：一只票跌破自己的均线就卖、不买。还可以把本金分成几份错开调仓（sleeves），并按组合自身的波动自动增减仓位（vol_target_pct）。".into(),
        steps: vec![
            "调仓日：每隔 rebalance_days 个交易日的收盘（offset 是从第几天开始数）。信号检查日：每隔 risk_days 个交易日的收盘，0 表示只在调仓日检查。决定的单子第二天开盘成交。".into(),
            "大盘信号：regime_sma > 0 时，SPY 收盘价低于它自己最近 regime_sma 天的均线，就全部卖出拿现金，不开新仓。".into(),
            "个股信号：trend_sma > 0 时，一只票的收盘价低于它自己最近 trend_sma 天的均线，持有的就卖，没持有的不买。".into(),
            "波动目标：vol_target_pct > 0 时，每个决定日按计划中的持仓比例回算这个组合最近 20 个交易日的年化波动。高于目标，就把所有仓位按比例缩到「目标 ÷ 实际波动」，其余拿现金；波动回落再把仓位补回来，但每只票最多补到一份（净值的 1/top_n）。偏离不到 15% 时不动。它是按波动调仓位，不是预判大跌：实测通常在下跌开始 4 到 6 个交易日之后才减仓，从平静中突然开始的下跌它来不及反应。".into(),
            "排名：blend = 1 时，过去 63、126、252 个交易日三段涨幅各自排名，取平均名次；blend = 0 时，跳过最近 skip 天，按之前 lookback 天的涨幅排名。能参与排名的条件：今天有行情、有足够长的连续日线、最近 20 天日均成交额 ≥ min_dollar_volume_m 百万美元、窗口里没有单日涨超 100% 或跌超 50% 的异常日。".into(),
            "调仓日还会卖出：排名掉出前 hold_rank 名的、涨幅不为正的、不再合格的。信号检查日不因为排名换仓。".into(),
            "有空位时，在排名前 hold_rank 名里从前到后买入还没持有、涨幅为正、通过个股信号的票，直到持仓数达到 top_n；找不到合适的就空着拿现金。每个新仓位 = 净值的 1/top_n；现金不够就把可用现金平分。继续持有的仓位不动。".into(),
            "risk_days 必须能整除 rebalance_days。两者都不小于 5 时，一周之内最多一个决定日，最多 top_n 卖加 top_n 买，每周不超过 10 笔成交；设得更小时由引擎的每周上限兜底。".into(),
            "分份：sleeves > 1 时，本金平均分成几份，每一份都按同样的规则独立运作，调仓日依次错开 rebalance_days ÷ sleeves 个交易日。页面上看到的是几份合起来的账户；成交原因前面的 S1、S2 表示它属于第几份。每周成交上限是对每一份单独计算的。".into(),
        ],
        reason_help: "buy 后面是买入时的排名和涨幅；hold 表示继续持有；exit 后面是卖出原因：risk-off 是大盘信号，below its N-day average 是个股信号，其余是排名、涨幅或数据检查。带 signal check 的是信号检查日做的决定。".into(),
        params: vec![
            // Defaults are the book chosen in docs/research/momentum-guard.md (round 2), so
            // picking this strategy on the page and pressing Run shows the documented book.
            param("blend", "Blend 3/6/12-month ranks", 0.0, (0.0, 1.0), true, "1 = mean of the ranks on 63, 126 and 252 sessions (lookback and skip unused). 0 = one lookback that skips the last skip sessions."),
            param("lookback", "Lookback (sessions)", 252.0, (20.0, 504.0), true, "Only when blend = 0. 126 ≈ six months."),
            param("skip", "Skip most recent (sessions)", 21.0, (0.0, 63.0), true, "Only when blend = 0. Leave out the last month: short-term moves tend to reverse."),
            param("top_n", "Hold at most N", 3.0, (1.0, 5.0), true, "New positions are 1/N of equity each."),
            param("hold_rank", "Keep while rank ≤", 9.0, (1.0, 100.0), true, "The hold band: on a rebalance day a holding is sold when it falls below this rank. Must be ≥ top_n."),
            param("rebalance_days", "Rebalance every (sessions)", 20.0, (1.0, 63.0), true, "5 ≈ weekly."),
            param("offset", "Offset (sessions)", 0.0, (0.0, 62.0), true, "Which session of each cycle rebalances; must be below rebalance_days."),
            param("risk_days", "Check signals every (sessions)", 5.0, (0.0, 21.0), true, "Between rebalances, sell on the two signals and refill every N sessions. 0 = only on rebalance days. Must divide rebalance_days."),
            param("trend_sma", "Stock trend average (sessions)", 0.0, (0.0, 250.0), true, "Sell a holding, and never buy a name, whose close is below its own N-day average. 0 = off."),
            param("regime_sma", "SPY regime average (sessions)", 0.0, (0.0, 300.0), true, "Risk-off below SPY's N-day average: sell everything, buy nothing. 0 = off (and SPY is not required)."),
            param("min_dollar_volume_m", "Min daily dollar volume ($M)", 20.0, (0.0, 10_000.0), false, "Mean close × volume over the last 20 sessions. 0 = off."),
            param("vol_target_pct", "Volatility target (% a year)", 50.0, (0.0, 200.0), false, "On a risk-on decision day, scale the planned book so its last-20-session volatility, annualised, is about this. 0 = off."),
            param("sleeves", "Sleeves", 4.0, (1.0, 8.0), true, "Split the capital into N copies of these rules whose rebalance days are staggered by rebalance_days / N sessions. Must divide rebalance_days."),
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
    /// Rule V's annualised volatility target, in percent; 0 = off.
    pub vol_target_pct: f64,
    /// Sleeve count. Validated against `rebalance_days`, otherwise unused here: the
    /// web handler builds one strategy per sleeve.
    pub sleeves: usize,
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
            vol_target_pct: p["vol_target_pct"],
            sleeves: count(p, "sleeves"),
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
        if !s.rebalance_days.is_multiple_of(s.sleeves) {
            return Err(format!(
                "sleeves must divide rebalance_days (got sleeves {}, rebalance_days {}): each sleeve rebalances rebalance_days / sleeves sessions after the previous one",
                s.sleeves, s.rebalance_days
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

    /// The planned book's annualised volatility for rule V: the population standard
    /// deviation of its last `VOL_WINDOW` daily returns, times √252. With mᵢ the
    /// number of closes the context shows for planned name i (so cᵢ[mᵢ − 1] is the
    /// latest), the return at step j (`VOL_WINDOW` down to 1) is
    /// Σ (wᵢ / S) · (cᵢ[mᵢ − j] / cᵢ[mᵢ − j − 1] − 1). Step j = 1 is today's return
    /// (known at the decision, which is made at today's close); step j = `VOL_WINDOW`
    /// reads cᵢ[mᵢ − 21], so a name needs `VOL_WINDOW + 1` closes and one with fewer
    /// adds 0 to every step. Steps line up by position in each name's own bars, not
    /// by date.
    fn book_vol(ctx: &StrategyContext, planned: &[(&Symbol, f64)], s: f64) -> f64 {
        let mut rets = [0.0; VOL_WINDOW];
        for (sym, w) in planned {
            let Some(c) = ctx.bars.get(*sym) else {
                continue;
            };
            let m = c.len();
            if m < VOL_WINDOW + 1 {
                continue;
            }
            // m ≥ 21 and j ≤ 20, so m − j − 1 ≥ 0: every step reads two real closes.
            for (k, j) in (1..=VOL_WINDOW).rev().enumerate() {
                rets[k] += (w / s) * (c[m - j].close / c[m - j - 1].close - 1.0);
            }
        }
        let mean = rets.iter().sum::<f64>() / VOL_WINDOW as f64;
        let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / VOL_WINDOW as f64;
        var.sqrt() * 252f64.sqrt()
    }

    /// Rule V on a risk-on book. S = the planned (weight > 0) exposure, budget =
    /// `min(1, max_gross)`, g = budget · `min(1, target / vol)`.
    ///
    /// - S > (1 + `VOL_BAND`) · g: every planned weight is multiplied by g / S.
    /// - S < (1 − `VOL_BAND`) · g: with slot = budget / `top_n`, each planned weight w
    ///   becomes `min(w · g / S, max(w, slot))`. A name below one slot rises to at most
    ///   one slot; a name at or above a slot is left alone; the rest stays in cash.
    ///   Each weight is at most its proportional share w · g / S, so the book never
    ///   ends above g. The cap is there because the uncapped version turned one
    ///   qualifying name in a calm market into 100% of the book: the top-up is meant
    ///   to restore what the rule cut, not to concentrate.
    /// - Otherwise nothing changes. Exits (weight 0) are always left alone.
    ///
    /// vol = 0 (flat prices) gives g = budget, as the rule says. A non-finite vol (a
    /// zero close in the window makes a return infinite) is a case the rule does not
    /// cover: there is no number to scale by, so the book is left as it is.
    fn vol_target(&self, ctx: &StrategyContext, book: &mut [Target]) {
        if self.vol_target_pct <= 0.0 {
            return;
        }
        let planned: Vec<(&Symbol, f64)> = book
            .iter()
            .filter(|t| t.weight > 0.0)
            .map(|t| (&t.symbol, t.weight))
            .collect();
        let s: f64 = planned.iter().map(|(_, w)| w).sum();
        if s <= 0.0 {
            return;
        }
        let vol = Self::book_vol(ctx, &planned, s);
        if !vol.is_finite() {
            return; // a non-positive close somewhere: no number to act on
        }
        let budget = ctx.max_gross.min(1.0);
        let g = if vol > 0.0 {
            budget * (self.vol_target_pct / 100.0 / vol).min(1.0)
        } else {
            budget
        };
        let head = format!(
            " · vol target: book {:.0}% vs {:.0}%",
            vol * 100.0,
            self.vol_target_pct
        );
        if s > (1.0 + VOL_BAND) * g {
            let suffix = format!("{head}, exposure to {:.0}%", g * 100.0);
            for t in book.iter_mut().filter(|t| t.weight > 0.0) {
                t.weight *= g / s;
                t.reason.push_str(&suffix);
            }
        } else if s < (1.0 - VOL_BAND) * g {
            let slot = budget / self.top_n as f64;
            let suffix = format!("{head}, topped up");
            for t in book.iter_mut().filter(|t| t.weight > 0.0) {
                let w = (t.weight * g / s).min(t.weight.max(slot));
                // g / S > 1 / (1 − VOL_BAND) here, so w ≥ the old weight, and equal
                // exactly when the old weight is at or above a slot.
                if w != t.weight {
                    t.weight = w;
                    t.reason.push_str(&suffix);
                }
            }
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
        // Rule V reads VOL_WINDOW + 1 closes (20 returns ending today); only asked for
        // when it is on, so a run with it off sees exactly the bars it saw before rule
        // V existed.
        let vol = if self.vol_target_pct > 0.0 {
            VOL_WINDOW + 1
        } else {
            0
        };
        self.need()
            .max(self.trend_sma)
            .max(self.regime_sma)
            .max(ADV_DAYS)
            .max(vol)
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

        let mut book = hold_band_book(exits, kept, entries, self.top_n, ctx.max_gross);
        self.vol_target(ctx, &mut book);
        Some(book)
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
            vol_target_pct: 0.0,
            sleeves: 1,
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
        // The defaults are the chosen book: 12-1 momentum, no moving-average signals,
        // a volatility target (which needs 21 closes).
        let (s, _) = build(ID, &HashMap::new()).unwrap();
        assert_eq!(s.lookback(), 274, "max(252 + 21 + 1, 0, 0, 20, 21)");
        assert!(
            s.required_symbols().is_empty(),
            "no market filter by default"
        );
        let with_filter = HashMap::from([("regime_sma".to_string(), 200.0)]);
        let (s, _) = build(ID, &with_filter).unwrap();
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
        assert!(err(&[("hold_rank", 2.0)]).contains("hold_rank must be at least top_n"));
        assert!(
            err(&[("offset", 20.0)]).contains("offset must be less than rebalance_days"),
            "rebalance_days defaults to 20"
        );
        let e = err(&[("rebalance_days", 20.0), ("risk_days", 3.0)]);
        assert!(e.contains("risk_days must divide rebalance_days"), "{e}");
        assert!(build(ID, &p(&[("blend", 2.0)])).is_err());
        assert!(build(ID, &p(&[("top_n", 6.0)])).is_err());
        assert!(build(ID, &p(&[("rebalance_days", 20.0), ("risk_days", 5.0)])).is_ok());
        assert!(
            build(ID, &p(&[("risk_days", 10.0)])).is_ok(),
            "10 divides 20"
        );
        assert!(
            build(ID, &p(&[("top_n", 5.0), ("hold_rank", 5.0)])).is_ok(),
            "hold_rank may equal top_n"
        );

        let (s, filled) = build(ID, &HashMap::new()).unwrap();
        assert_eq!(s.id(), ID);
        // The spec's table: key, default, min, max, whole number.
        let want = [
            ("blend", 0.0, 0.0, 1.0, true),
            ("lookback", 252.0, 20.0, 504.0, true),
            ("skip", 21.0, 0.0, 63.0, true),
            ("top_n", 3.0, 1.0, 5.0, true),
            ("hold_rank", 9.0, 1.0, 100.0, true),
            ("rebalance_days", 20.0, 1.0, 63.0, true),
            ("offset", 0.0, 0.0, 62.0, true),
            ("risk_days", 5.0, 0.0, 21.0, true),
            ("trend_sma", 0.0, 0.0, 250.0, true),
            ("regime_sma", 0.0, 0.0, 300.0, true),
            ("min_dollar_volume_m", 20.0, 0.0, 10_000.0, false),
            ("vol_target_pct", 50.0, 0.0, 200.0, false),
            ("sleeves", 4.0, 1.0, 8.0, true),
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

    // ---- rule V, the volatility target -------------------------------------------

    /// 26 bars (today = day 25) whose daily returns alternate +`up` (odd days) and
    /// −`down` (even days): the last 20 returns are ten of each.
    fn zigzag(sym: &str, up: f64, down: f64) -> Vec<Bar> {
        let mut closes = vec![100.0];
        for i in 1..26 {
            let last = closes[i - 1];
            closes.push(if i % 2 == 1 {
                last * (1.0 + up)
            } else {
                last * (1.0 - down)
            });
        }
        bars(sym, &closes)
    }

    const V_TODAY: i64 = 25 * DAY;

    fn voltarget(top_n: usize, hold_rank: usize, pct: f64) -> MomentumGuard {
        MomentumGuard {
            vol_target_pct: pct,
            ..strat(top_n, hold_rank)
        }
    }

    /// Hold `w` of 100k equity in `sym` (at its last close).
    fn hold_at<'a>(u: &HashMap<Symbol, Vec<Bar>>, sym: &'a str, w: f64) -> (&'a str, f64) {
        let close = u[&Symbol::from(sym)].last().unwrap().close;
        (sym, w * 100_000.0 / close)
    }

    fn decide_v(
        s: &MomentumGuard,
        u: &HashMap<Symbol, Vec<Bar>>,
        held: &[(&str, f64)],
    ) -> Vec<Target> {
        decide(s, u, V_TODAY, 0, held, 100_000.0).unwrap()
    }

    /// ±2%/−1% zigzag: returns +0.02 ×10 and −0.01 ×10, mean 0.005, population
    /// standard deviation exactly 0.015, so vol = 0.015 · √252 = 23.81%. A 12% target
    /// gives g = 0.12 / 0.2381176 = 0.5039526. A sample deviation (÷19) would give
    /// 0.4911923, and no √252 would give no scaling at all.
    const HAND_G: f64 = 0.503_952_630_678_969_6;

    #[test]
    fn a_volatile_book_is_scaled_to_target_over_vol_by_hand() {
        let u = universe(vec![zigzag("A", 0.02, 0.01)]);
        let book = decide_v(&voltarget(1, 1, 12.0), &u, &[]);
        assert_eq!(syms(&book), ["A"]);
        assert!((book[0].weight - HAND_G).abs() < 1e-9, "{}", book[0].weight);
        assert_eq!(
            reason(&book, "A"),
            "buy: mom(4,1) +2.0%, rank 1/1 · vol target: book 24% vs 12%, exposure to 50%"
        );
        // Off: the same book at full size, reason untouched.
        let off = decide_v(&voltarget(1, 1, 0.0), &u, &[]);
        assert_eq!(rows(&off), [("A", 1.0)]);
        assert_eq!(reason(&off, "A"), "buy: mom(4,1) +2.0%, rank 1/1");
        // And the strategy asks for the 21 closes it reads.
        assert_eq!(voltarget(1, 1, 12.0).lookback(), VOL_WINDOW + 1);
        assert_eq!(voltarget(1, 1, 0.0).lookback(), ADV_DAYS, "off: as before");
    }

    #[test]
    fn a_calm_book_is_left_alone() {
        // +0.2% / −0.1%: vol 2.4%, under a 12% target: g = 1 = S.
        let u = universe(vec![zigzag("A", 0.002, 0.001)]);
        let book = decide_v(&voltarget(1, 1, 12.0), &u, &[]);
        assert_eq!(rows(&book), [("A", 1.0)]);
        assert_eq!(reason(&book, "A"), "buy: mom(4,1) +0.2%, rank 1/1");
    }

    #[test]
    fn inside_the_dead_band_nothing_changes_on_either_side() {
        // g = 0.50395: the band is 0.42836 .. 0.57955.
        let u = universe(vec![zigzag("A", 0.02, 0.01)]);
        let s = voltarget(1, 1, 12.0);
        let kept = "hold: mom(4,1) +2.0%, rank 1/1 (hold while <= 1)";
        for w in [0.57, 0.43] {
            let book = decide_v(&s, &u, &[hold_at(&u, "A", w)]);
            assert!((book[0].weight - w).abs() < 1e-12, "{w}");
            assert_eq!(reason(&book, "A"), kept);
        }
        // Above the band: scaled down to g.
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.59)]);
        assert!((book[0].weight - HAND_G).abs() < 1e-9);
        assert_eq!(
            reason(&book, "A"),
            format!("{kept} · vol target: book 24% vs 12%, exposure to 50%")
        );
        // Below it: topped up. top_n 1, so slot = 1 and the cap is w · g / S = g.
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.42)]);
        assert!((book[0].weight - HAND_G).abs() < 1e-9);
        assert_eq!(
            reason(&book, "A"),
            format!("{kept} · vol target: book 24% vs 12%, topped up")
        );
    }

    #[test]
    fn a_scaled_down_book_is_scaled_back_up_when_vol_falls() {
        let s = voltarget(1, 1, 12.0);
        let wild = universe(vec![zigzag("A", 0.02, 0.01)]);
        let down = decide_v(&s, &wild, &[]);
        assert!((down[0].weight - HAND_G).abs() < 1e-9);
        // Later: held at that weight, the stock has calmed down. g = 1, S = 0.504.
        // top_n 1, so slot = 1: min(0.504 · 1 / 0.504, max(0.504, 1)) = 1.
        let calm = universe(vec![zigzag("A", 0.002, 0.001)]);
        let up = decide_v(&s, &calm, &[hold_at(&calm, "A", HAND_G)]);
        assert!((up[0].weight - 1.0).abs() < 1e-12);
        assert_eq!(
            reason(&up, "A"),
            "hold: mom(4,1) +0.2%, rank 1/1 (hold while <= 1) · vol target: book 2% vs 12%, topped up"
        );
    }

    #[test]
    fn entries_and_kept_names_are_scaled_together_and_exits_are_untouched() {
        // A held at 50%, B enters at 50%; both zigzag the same way, so the book does
        // too: g = HAND_G, S = 1. X falls and is sold on momentum.
        let mut u = universe(vec![zigzag("A", 0.02, 0.01), zigzag("B", 0.02, 0.01)]);
        let falling: Vec<f64> = (0..26).map(|i| 200.0 - i as f64).collect();
        u.insert(Symbol::from("X"), bars("X", &falling));
        let s = voltarget(2, 3, 12.0);
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.5), ("X", 10.0)]);
        assert_eq!(syms(&book), ["X", "B", "A"]);
        let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
        assert_eq!(w["X"], 0.0);
        assert_eq!(reason(&book, "X"), "exit: momentum -2.2% is not positive");
        for k in ["A", "B"] {
            assert!((w[k] - 0.5 * HAND_G).abs() < 1e-9, "{k} {}", w[k]);
            assert!(reason(&book, k).ends_with(" · vol target: book 24% vs 12%, exposure to 50%"));
        }
    }

    #[test]
    fn rule_v_does_not_run_on_a_risk_off_day() {
        let s = MomentumGuard {
            regime_sma: 3,
            ..voltarget(1, 1, 12.0)
        };
        let mut u = universe(vec![zigzag("A", 0.02, 0.01)]);
        let mut spy = vec![400.0; 25];
        spy.push(390.0);
        u.insert(Symbol::from("SPY"), bars("SPY", &spy));
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.5)]);
        assert_eq!(rows(&book), [("A", 0.0)]);
        assert_eq!(
            reason(&book, "A"),
            "exit: risk-off, SPY below its 3-day average"
        );
    }

    #[test]
    fn a_planned_name_short_of_21_bars_adds_zero_to_every_step() {
        // A zigzags (26 bars; the 20 returns on bars 6..=25 are ten +2% and ten −1%,
        // so A alone gives HAND_G); B has the same shape but only its last 20 bars, which
        // is enough to rank (6) and too few for rule V (21). Both enter at 50%. The
        // book's returns are then 0.5 · A's: vol 11.9%, and a 6% target again gives
        // g = HAND_G. Dropping B and renormalising A to 100% would give half that.
        let b: Vec<Bar> = zigzag("B", 0.03, 0.02).split_off(6);
        assert_eq!(b.len(), VOL_WINDOW);
        let u = universe(vec![zigzag("A", 0.02, 0.01), b]);
        let book = decide_v(&voltarget(2, 2, 6.0), &u, &[]);
        let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
        assert_eq!(w.len(), 2);
        for k in ["A", "B"] {
            assert!((w[k] - 0.5 * HAND_G).abs() < 1e-9, "{k} {}", w[k]);
        }
        assert!(reason(&book, "A").ends_with("book 12% vs 6%, exposure to 50%"));
    }

    /// Population standard deviation × √252, written out independently of `book_vol`.
    fn annualised(rets: &[f64]) -> f64 {
        let n = rets.len() as f64;
        let mean = rets.iter().sum::<f64>() / n;
        (rets.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>() / n).sqrt() * 252f64.sqrt()
    }

    #[test]
    fn exactly_21_closes_read_all_20_steps_and_20_closes_add_zero() {
        // 21 closes c[0..=20] = zigzag bars 5..=25, m = 21. Steps 20..1 read the
        // returns on local bars 1..=20 = zigzag bars 6..=25: ten +2% and ten −1%, the
        // same 20 the full series gives, so g = HAND_G and nothing is skipped.
        let a21: Vec<Bar> = zigzag("A", 0.02, 0.01).split_off(5);
        assert_eq!(a21.len(), VOL_WINDOW + 1);
        let book = decide_v(&voltarget(1, 1, 12.0), &universe(vec![a21]), &[]);
        assert_eq!(syms(&book), ["A"]);
        assert!((book[0].weight - HAND_G).abs() < 1e-9, "{}", book[0].weight);
        assert!(reason(&book, "A").ends_with(" · vol target: book 24% vs 12%, exposure to 50%"));
        // One close fewer (zigzag bars 6..=25): A adds 0 to every step, the book's
        // returns are all 0, vol = 0, g = budget = 1 = S: left alone.
        let a20: Vec<Bar> = zigzag("A", 0.02, 0.01).split_off(6);
        assert_eq!(a20.len(), VOL_WINDOW);
        let book = decide_v(&voltarget(1, 1, 12.0), &universe(vec![a20]), &[]);
        assert_eq!(rows(&book), [("A", 1.0)]);
        assert_eq!(reason(&book, "A"), "buy: mom(4,1) +2.0%, rank 1/1");
    }

    #[test]
    fn the_vol_window_is_the_20_returns_ending_today() {
        // Calm +0.2% (odd bars) / −0.1% (even bars) except +8% returns on chosen bars;
        // bar 25 is today. The rule reads the returns on bars 6..=25. The momentum
        // part (mom(4,1): bars 20 → 24) never sees a spike on bar 25 or before 20.
        let series = |spikes: &[usize]| {
            let mut closes = vec![100.0];
            for i in 1..26 {
                let r = if spikes.contains(&i) {
                    0.08
                } else if i % 2 == 1 {
                    0.002
                } else {
                    -0.001
                };
                closes.push(closes[i - 1] * (1.0 + r));
            }
            universe(vec![bars("A", &closes)])
        };
        let s = voltarget(1, 1, 12.0);
        let calm = "buy: mom(4,1) +0.2%, rank 1/1";
        // No spike: ten +0.2% and ten −0.1%, vol 2.38% < 12%: g = 1 = S, left alone.
        let book = decide_v(&s, &series(&[]), &[]);
        assert_eq!(rows(&book), [("A", 1.0)]);
        assert_eq!(reason(&book, "A"), calm);
        // The spike 21 returns back (bar 5, step j = 21): just outside, still alone.
        // (The old window, ending yesterday, read bars 5..=24 and would have cut.)
        let book = decide_v(&s, &series(&[5]), &[]);
        assert_eq!(rows(&book), [("A", 1.0)]);
        assert_eq!(reason(&book, "A"), calm);
        // The same spike on today's bar (j = 1): the 20 returns are +8%, nine +0.2%
        // (odd bars 7..=23) and ten −0.1% (even bars 6..=24). Mean 0.0044, population
        // deviation 0.017405, vol 27.63%, g = 0.12 / 0.27630 = 0.43431 < 0.85: cut.
        let mut rets = vec![0.08];
        rets.extend([0.002; 9]);
        rets.extend([-0.001; 10]);
        let vol = annualised(&rets);
        assert!((vol - 0.276_298_534_198_066_3).abs() < 1e-12, "{vol}");
        let book = decide_v(&s, &series(&[25]), &[]);
        assert!(
            (book[0].weight - 0.434_312_836_107_835_7).abs() < 1e-9,
            "{}",
            book[0].weight
        );
        assert_eq!(
            reason(&book, "A"),
            format!("{calm} · vol target: book 28% vs 12%, exposure to 43%")
        );
        // Spikes on bars 6 and 25, the two ends of the window: both are read. Two
        // +8%, nine +0.2% (odd 7..=23), nine −0.1% (even 8..=24): vol 37.93%.
        let mut rets = vec![0.08, 0.08];
        rets.extend([0.002; 9]);
        rets.extend([-0.001; 9]);
        let vol = annualised(&rets);
        assert!((vol - 0.379_280_331_680_934_95).abs() < 1e-12, "{vol}");
        let book = decide_v(&s, &series(&[6, 25]), &[]);
        assert!(
            (book[0].weight - 0.12 / vol).abs() < 1e-9,
            "{} vs {}",
            book[0].weight,
            0.12 / vol
        );
        assert_eq!(
            reason(&book, "A"),
            format!("{calm} · vol target: book 38% vs 12%, exposure to 32%")
        );
    }

    // ---- rule V's top-up is capped at one slot -----------------------------------

    /// The ±0.2%/−0.1% zigzag: vol 2.38%, so a 12% target gives g = budget.
    fn calm(sym: &str) -> Vec<Bar> {
        zigzag(sym, 0.002, 0.001)
    }

    #[test]
    fn a_single_entry_at_one_slot_is_not_topped_up_to_the_whole_book() {
        // top_n 3, one calm name enters at 1/3. g = 1, S = 1/3 < 0.85: top-up, slot
        // = 1/3. min(1/3 · 3, max(1/3, 1/3)) = 1/3: unchanged, no suffix. (Before the
        // cap it became 1/3 · g / S = 100% of the book.)
        let u = universe(vec![calm("A")]);
        let book = decide_v(&voltarget(3, 3, 12.0), &u, &[]);
        assert_eq!(rows(&book), [("A", 1.0 / 3.0)]);
        assert_eq!(reason(&book, "A"), "buy: mom(4,1) +0.2%, rank 1/1");
    }

    #[test]
    fn a_name_below_one_slot_rises_to_one_slot_and_one_above_is_left_alone() {
        let s = voltarget(3, 3, 12.0);
        let u = universe(vec![calm("A")]);
        let kept = "hold: mom(4,1) +0.2%, rank 1/1 (hold while <= 3)";
        // Held at 0.10: g = 1, g / S = 10. min(0.10 · 10, max(0.10, 1/3)) = 1/3.
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.10)]);
        assert!(
            (book[0].weight - 1.0 / 3.0).abs() < 1e-15,
            "{}",
            book[0].weight
        );
        assert_eq!(
            reason(&book, "A"),
            format!("{kept} · vol target: book 2% vs 12%, topped up")
        );
        // Held at 0.50: g / S = 2. min(0.50 · 2, max(0.50, 1/3)) = 0.50: unchanged,
        // so no suffix (the suffix goes only on a weight that moved).
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.50)]);
        assert!((book[0].weight - 0.50).abs() < 1e-12, "{}", book[0].weight);
        assert_eq!(reason(&book, "A"), kept);
    }

    #[test]
    fn a_top_up_never_takes_the_book_past_g() {
        // A and B zigzag ±2%/−1% alike, so the book does too: g = HAND_G = 0.50395.
        // Both held at 0.20: S = 0.40 < 0.85 · g = 0.42836, top-up with slot 1/3.
        // Each: min(0.20 · g / 0.40, max(0.20, 1/3)) = g / 2 = 0.25198; the slot cap
        // does not bind, the proportional one does, and the book ends at g exactly.
        let u = universe(vec![zigzag("A", 0.02, 0.01), zigzag("B", 0.02, 0.01)]);
        let s = voltarget(3, 3, 12.0);
        let book = decide_v(&s, &u, &[hold_at(&u, "A", 0.20), hold_at(&u, "B", 0.20)]);
        let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
        for k in ["A", "B"] {
            assert!((w[k] - HAND_G / 2.0).abs() < 1e-9, "{k} {}", w[k]);
            assert!(reason(&book, k).ends_with(" · vol target: book 24% vs 12%, topped up"));
        }
        // And over a grid of starting weights below the band, calm (g = 1) or
        // volatile (g = HAND_G): the sum never exceeds g, nothing falls, nothing rises
        // past max(w, slot).
        let mut topped = 0;
        for (series, g) in [(calm as fn(&str) -> Vec<Bar>, 1.0), (volatile, HAND_G)] {
            let u = universe(vec![series("A"), series("B")]);
            for wa in [0.02, 0.10, 0.20, 1.0 / 3.0, 0.40] {
                for wb in [0.01, 0.05, 0.15, 0.30] {
                    if wa + wb >= (1.0 - VOL_BAND) * g {
                        continue; // not a top-up
                    }
                    topped += 1;
                    let book = decide_v(&s, &u, &[hold_at(&u, "A", wa), hold_at(&u, "B", wb)]);
                    let w: HashMap<&str, f64> = rows(&book).into_iter().collect();
                    assert!(w["A"] + w["B"] <= g + 1e-12, "{wa} {wb}: {w:?}");
                    for (k, w0) in [("A", wa), ("B", wb)] {
                        assert!(w[k] >= w0 - 1e-12, "{k} fell: {wa} {wb}");
                        assert!(w[k] <= w0.max(1.0 / 3.0) + 1e-12, "{k} past a slot");
                    }
                }
            }
        }
        assert!(topped > 20, "{topped}");
    }

    /// The ±2%/−1% zigzag: vol 23.81%, so a 12% target gives g = HAND_G · budget.
    fn volatile(sym: &str) -> Vec<Bar> {
        zigzag(sym, 0.02, 0.01)
    }

    /// `decide` at `V_TODAY` with a given `max_gross`, on any day index.
    fn decide_gross(
        s: &MomentumGuard,
        u: &HashMap<Symbol, Vec<Bar>>,
        day_index: usize,
        held: &[(&str, f64)],
        max_gross: f64,
    ) -> Vec<Target> {
        let bars = view(u);
        let positions: HashMap<Symbol, f64> =
            held.iter().map(|(s, q)| (Symbol::from(*s), *q)).collect();
        s.targets(&StrategyContext {
            ts: V_TODAY,
            bars: &bars,
            positions: &positions,
            equity: 100_000.0,
            day_index,
            max_gross,
        })
        .unwrap()
    }

    #[test]
    fn rule_v_scales_to_the_max_gross_budget() {
        // max_gross 0.6: the entry is 0.6, g = 0.6 · HAND_G = 0.302. With a budget of
        // 1 instead, g would be 0.504 and the weight would land there.
        let u = universe(vec![zigzag("A", 0.02, 0.01)]);
        let book = decide_gross(&voltarget(1, 1, 12.0), &u, 0, &[], 0.6);
        assert!(
            (book[0].weight - 0.6 * HAND_G).abs() < 1e-9,
            "{}",
            book[0].weight
        );
        assert!(reason(&book, "A").ends_with("exposure to 30%"));
        // The top-up's slot is budget / top_n too. top_n 3, max_gross 0.6, calm A
        // held at 0.05: g = 0.6, S = 0.05 < 0.51, slot = 0.2.
        // min(0.05 · 0.6 / 0.05, max(0.05, 0.2)) = 0.2 (a slot of 1/3 would give 1/3).
        let u = universe(vec![calm("A")]);
        let book = decide_gross(
            &voltarget(3, 3, 12.0),
            &u,
            0,
            &[hold_at(&u, "A", 0.05)],
            0.6,
        );
        assert!((book[0].weight - 0.2).abs() < 1e-12, "{}", book[0].weight);
        assert!(reason(&book, "A").ends_with(" · vol target: book 2% vs 12%, topped up"));
    }

    /// Rebalance every 10, signal check every 5, no stock signal: on day 5 a held
    /// name is kept whatever its momentum, so rule V sees it.
    fn v_checker(pct: f64) -> MomentumGuard {
        MomentumGuard {
            rebalance_days: 10,
            risk_days: 5,
            ..voltarget(1, 1, pct)
        }
    }

    #[test]
    fn a_flat_book_has_zero_vol_and_is_scaled_to_the_full_budget() {
        // vol = 0 → g = budget = 1; held at 0.5, so S < 0.85: top-up. top_n 1, so
        // slot = 1: min(0.5 · 1 / 0.5, max(0.5, 1)) = 1.
        let u = universe(vec![bars("Z", &[100.0; 26])]);
        let book = decide_gross(&v_checker(12.0), &u, 5, &[hold_at(&u, "Z", 0.5)], 1.0);
        assert_eq!(rows(&book), [("Z", 1.0)]);
        assert_eq!(
            reason(&book, "Z"),
            "hold: signal check · vol target: book 0% vs 12%, topped up"
        );
        // Same with max_gross 0.8: g = slot = 0.8, so to 80%.
        let book = decide_gross(&v_checker(12.0), &u, 5, &[hold_at(&u, "Z", 0.5)], 0.8);
        assert!((book[0].weight - 0.8).abs() < 1e-12);
    }

    #[test]
    fn a_non_finite_vol_leaves_the_book_alone() {
        // A zero close in the window makes a return infinite and vol NaN: there is no
        // number to scale by, so rule V does nothing (documented on `vol_target`).
        let mut closes = vec![100.0; 26];
        closes[12] = 0.0;
        let u = universe(vec![bars("Z", &closes)]);
        let book = decide_gross(&v_checker(12.0), &u, 5, &[hold_at(&u, "Z", 0.5)], 1.0);
        assert!((book[0].weight - 0.5).abs() < 1e-12);
        assert_eq!(reason(&book, "Z"), "hold: signal check");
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

    #[test]
    fn rule_v_runs_through_the_engine_when_every_name_shows_exactly_21_bars() {
        // lookback 20, skip 0, every signal off: lookback() = 21, so the engine cuts
        // every context slice to 21 bars, exactly what rule V's 20 returns ending
        // today read (step 20 reads c[0]). It must fire, not panic or skip names.
        let u = synthetic(300);
        let g = MomentumGuard {
            lookback: 20,
            skip: 0,
            rebalance_days: 5,
            vol_target_pct: 10.0,
            ..strat(3, 5)
        };
        assert_eq!(g.lookback(), VOL_WINDOW + 1);
        let run = run_portfolio(&u, &g, &cfg(None), Window::Days(200), None);
        assert_eq!(run.days.len(), 200);
        assert!(run
            .days
            .iter()
            .flat_map(|d| &d.fills)
            .any(|f| f.reason.contains(" · vol target: book ")));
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

    // ---- sleeves --------------------------------------------------------------------

    #[test]
    fn build_refuses_sleeves_that_do_not_divide_rebalance_days() {
        let p = |kv: &[(&str, f64)]| -> HashMap<String, f64> {
            kv.iter().map(|(k, v)| (k.to_string(), *v)).collect()
        };
        let e = build(ID, &p(&[("rebalance_days", 20.0), ("sleeves", 3.0)]))
            .err()
            .unwrap();
        assert!(e.contains("sleeves must divide rebalance_days"), "{e}");
        assert!(e.contains("got sleeves 3, rebalance_days 20"), "{e}");
        assert!(build(ID, &p(&[("rebalance_days", 20.0), ("sleeves", 4.0)])).is_ok());
        assert!(build(ID, &p(&[("sleeves", 9.0)])).is_err(), "range 1..=8");
        assert!(build(ID, &p(&[("sleeves", 1.5)])).is_err(), "whole number");
        assert!(
            build(ID, &p(&[("vol_target_pct", 12.5)])).is_ok(),
            "fractional"
        );
        assert!(build(ID, &p(&[("vol_target_pct", 201.0)])).is_err());
    }

    #[test]
    fn sleeves_are_the_sum_of_staggered_single_runs() {
        use crate::domain::portfolio::FillRecord;
        use crate::engine::portfolio::run_portfolio_sleeves;
        let u = synthetic(420);
        let base = MomentumGuard {
            lookback: 20,
            skip: 2,
            rebalance_days: 20,
            risk_days: 5,
            trend_sma: 20,
            regime_sma: 50,
            min_dollar_volume_m: 20.0,
            // Below the synthetic book's own vol (each name ≈ 18% a year, a 3-name
            // book ≈ 11%), so rule V scales down. At 25% g was 1 and only the old
            // uncapped top-up ever fired.
            vol_target_pct: 8.0,
            sleeves: 4,
            ..strat(3, 5)
        };
        let k = 4;
        let sleeves: Vec<MomentumGuard> = (0..k)
            .map(|i| MomentumGuard {
                offset: i * base.rebalance_days / k,
                ..base.clone()
            })
            .collect();
        assert_eq!(
            sleeves.iter().map(|s| s.offset).collect::<Vec<_>>(),
            [0, 5, 10, 15]
        );
        let refs: Vec<&dyn PortfolioStrategy> = sleeves
            .iter()
            .map(|s| s as &dyn PortfolioStrategy)
            .collect();
        let merged = run_portfolio_sleeves(&u, &refs, &cfg(None), Window::Days(300), None);
        let quarter = PortfolioConfig {
            starting_cash: 25_000.0,
            ..cfg(None)
        };
        let singles: Vec<_> = sleeves
            .iter()
            .map(|s| run_portfolio(&u, s, &quarter, Window::Days(300), None))
            .collect();

        assert_eq!(merged.days.len(), 300);
        for (d, day) in merged.days.iter().enumerate() {
            let sum: f64 = singles.iter().map(|r| r.days[d].equity).sum();
            assert!((day.equity - sum).abs() < 1e-9 * sum, "day {d}");
            // Exactly the union of the sleeves' fills, in sleeve order.
            let union: Vec<FillRecord> = singles
                .iter()
                .enumerate()
                .flat_map(|(i, r)| {
                    r.days[d].fills.iter().map(move |f| FillRecord {
                        reason: format!("S{}: {}", i + 1, f.reason),
                        ..f.clone()
                    })
                })
                .collect();
            assert_eq!(day.fills, union, "day {d}");
            let marked: f64 = day.positions.iter().map(|p| p.qty * p.price).sum();
            assert!((day.equity - day.cash - marked).abs() < 1e-6 * day.equity);
        }
        for r in &singles {
            assert!(
                r.days.iter().all(|d| d.positions.len() <= 3),
                "top_n per sleeve"
            );
        }
        let fills: u32 = singles.iter().map(|r| r.metrics.fills).sum();
        assert_eq!(merged.metrics.fills, fills);
        assert!(fills > 40, "the sleeves traded ({fills})");
        let reasons = || merged.days.iter().flat_map(|d| &d.fills).map(|f| &f.reason);
        for i in 1..=4 {
            let tag = format!("S{i}: ");
            assert!(reasons().any(|r| r.starts_with(&tag)), "{tag}");
        }
        assert!(
            reasons().any(|r| r.contains(" · vol target: book ")),
            "rule V fired somewhere"
        );
        let curve: Vec<f64> = merged.days.iter().map(|d| d.equity).collect();
        assert_eq!(
            merged.metrics.max_drawdown,
            crate::engine::metrics::max_drawdown(&curve)
        );
    }
}
