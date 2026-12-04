//! `xs_momentum`: cross-sectional momentum (Jegadeesh–Titman style). Rank every
//! symbol by its return over `lookback` sessions, skipping the most recent `skip`
//! (the short-term reversal month), and hold the top `top_n` long, optionally the
//! bottom `short_n` short. Rebalanced every N sessions.
//!
//! On a hand-picked list of today's winners this will look great: they are in the
//! list *because* their momentum worked. Read the result with that bias in mind.

use std::collections::HashMap;

use crate::domain::portfolio::StrategySpec;
use crate::traits::{PortfolioStrategy, StrategyContext, Target};

use super::{count, is_rebalance_day, param, sorted};

pub const ID: &str = "xs_momentum";

pub fn spec() -> StrategySpec {
    StrategySpec {
        id: ID.into(),
        name: "Cross-sectional momentum".into(),
        description: "Rank symbols by their return over the lookback, skipping the most recent sessions; long the top N, optionally short the bottom N, equal weight, rebalanced every N sessions.".into(),
        steps: vec![
            "每隔 rebalance_days 个交易日做一次决定；其他日子什么都不做，持仓原样保留。".into(),
            "调仓日收盘后，对每只有足够历史的票（lookback + skip + 1 根日线）算动量：跳过最近 skip 天，用 skip 天前的收盘价除以再往前 lookback 天的收盘价，减 1。跳过最近一段是因为短期涨跌容易反转。".into(),
            "按动量从高到低排名。前 top_n 名做多，等权；short_n > 0 时最后 short_n 名做空，等权。".into(),
            "权重：只做多时每只 gross ÷ top_n；有空头时多空各分 gross 的一半。没进名单的票权重 0，也就是清仓。".into(),
            "历史不够的票不参与排名；一只都不够时这天不动。".into(),
        ],
        reason_help: "reason 形如 mom(126,21) +34.2%, rank 2/10：按 126 天回看、跳过 21 天算出的动量是 +34.2%，在 10 只参与排名的票里排第 2。".into(),
        params: vec![
            param("lookback", "Lookback (sessions)", 126.0, (20.0, 504.0), true, "126 ≈ six months."),
            param("skip", "Skip most recent (sessions)", 21.0, (0.0, 63.0), true, "Leave out the last month: short-term moves tend to reverse."),
            param("top_n", "Long the top N", 5.0, (1.0, 50.0), true, "Equal weight across them."),
            param("short_n", "Short the bottom N", 0.0, (0.0, 50.0), true, "0 = long only. Needs shorts allowed."),
            param("rebalance_days", "Rebalance every (sessions)", 21.0, (1.0, 252.0), true, "21 ≈ monthly."),
            param("gross", "Gross exposure", 1.0, (0.1, 2.0), false, "Split half long, half short when shorting."),
        ],
    }
}

#[derive(Debug, Clone)]
pub struct XsMomentum {
    pub lookback: usize,
    pub skip: usize,
    pub top_n: usize,
    pub short_n: usize,
    pub rebalance_days: usize,
    pub gross: f64,
}

impl XsMomentum {
    pub fn from_params(p: &HashMap<String, f64>) -> Self {
        Self {
            lookback: count(p, "lookback"),
            skip: count(p, "skip"),
            top_n: count(p, "top_n"),
            short_n: count(p, "short_n"),
            rebalance_days: count(p, "rebalance_days"),
            gross: p["gross"],
        }
    }
}

impl PortfolioStrategy for XsMomentum {
    fn id(&self) -> &'static str {
        ID
    }

    fn lookback(&self) -> usize {
        self.lookback + self.skip + 1
    }

    fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
        if !is_rebalance_day(ctx.day_index, self.rebalance_days) {
            return None;
        }
        let need = self.lookback();
        let mut scored: Vec<(_, f64)> = sorted(ctx.bars)
            .into_iter()
            .filter(|(_, bars)| bars.len() >= need)
            .filter_map(|(sym, bars)| {
                let n = bars.len();
                let now = bars[n - 1 - self.skip].close;
                let then = bars[n - 1 - self.skip - self.lookback].close;
                let score = now / then - 1.0;
                (then > 0.0 && score.is_finite()).then_some((sym, score))
            })
            .collect();
        if scored.is_empty() {
            return None; // nobody has enough history yet: keep whatever is held
        }
        // Best first; the name breaks ties (the sort is stable and input is sorted).
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));

        let total = scored.len();
        let n_long = self.top_n.min(total);
        let n_short = self.short_n.min(total - n_long);
        let (g_long, g_short) = if n_short > 0 {
            (self.gross / 2.0, self.gross / 2.0)
        } else {
            (self.gross, 0.0)
        };
        Some(
            scored
                .into_iter()
                .enumerate()
                .map(|(rank, (sym, score))| {
                    let weight = if rank < n_long {
                        g_long / n_long as f64
                    } else if rank >= total - n_short {
                        -g_short / n_short as f64
                    } else {
                        0.0
                    };
                    Target {
                        symbol: sym.clone(),
                        weight,
                        reason: format!(
                            "mom({},{}) {:+.1}%, rank {}/{}",
                            self.lookback,
                            self.skip,
                            score * 100.0,
                            rank + 1,
                            total
                        ),
                    }
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::{Bar, Symbol};
    use crate::engine::strategies::test_util::closes;

    fn s(top_n: usize, short_n: usize) -> XsMomentum {
        XsMomentum {
            lookback: 4,
            skip: 1,
            top_n,
            short_n,
            rebalance_days: 3,
            gross: 1.0,
        }
    }

    #[test]
    fn ranks_on_the_skipped_window_and_splits_gross() {
        // lookback 4, skip 1 → score = close[n-2] / close[n-6] − 1; the last close is
        // ignored, so C's late spike does not count.
        let a = closes("A", &[100.0, 100.0, 110.0, 120.0, 130.0, 150.0, 90.0]); // +50%
        let b = closes("B", &[100.0, 100.0, 100.0, 100.0, 100.0, 90.0, 90.0]); // −10%
        let c = closes("C", &[100.0, 100.0, 100.0, 100.0, 100.0, 110.0, 500.0]); // +10%
        let short = closes("D", &[100.0, 100.0]); // not enough history: unranked
        let bars: HashMap<Symbol, &[Bar]> = HashMap::from([
            (Symbol::from("A"), &a[..]),
            (Symbol::from("B"), &b[..]),
            (Symbol::from("C"), &c[..]),
            (Symbol::from("D"), &short[..]),
        ]);
        let positions = HashMap::new();
        let ctx = |day_index| StrategyContext {
            ts: 6 * 86_400_000,
            bars: &bars,
            positions: &positions,
            equity: 1.0,
            day_index,
            max_gross: 1.0,
        };

        let book = s(1, 1).targets(&ctx(0)).unwrap();
        let got: Vec<(&str, f64)> = book.iter().map(|t| (t.symbol.as_str(), t.weight)).collect();
        assert_eq!(got, [("A", 0.5), ("C", 0.0), ("B", -0.5)]);
        assert_eq!(book[0].reason, "mom(4,1) +50.0%, rank 1/3");
        assert_eq!(book[2].reason, "mom(4,1) -10.0%, rank 3/3");

        let long_only = s(2, 0).targets(&ctx(3)).unwrap();
        let w: Vec<f64> = long_only.iter().map(|t| t.weight).collect();
        assert_eq!(w, [0.5, 0.5, 0.0], "all gross long when not shorting");

        assert!(s(1, 0).targets(&ctx(1)).is_none(), "not a rebalance day");
        assert_eq!(s(1, 0).lookback(), 6);
    }
}
