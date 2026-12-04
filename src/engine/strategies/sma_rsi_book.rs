//! `sma_rsi_book`: today's composite signal (`domain::signals`, the one the single-
//! symbol backtest and the morning report use) turned into a book. Buy / StrongBuy
//! names are held long at equal weight, Sell / StrongSell names short when shorting
//! is on, Hold names flat. Lets the per-symbol rule be judged as a portfolio.

use std::collections::HashMap;

use crate::domain::portfolio::StrategySpec;
use crate::domain::signals::{self, Rating};
use crate::traits::{PortfolioStrategy, StrategyContext, Target};

use super::{count, is_rebalance_day, param, sorted};

pub const ID: &str = "sma_rsi_book";

/// Bars the signal needs at minimum (SMA20).
const MIN_BARS: usize = 20;

pub fn spec() -> StrategySpec {
    StrategySpec {
        id: ID.into(),
        name: "SMA/RSI signal book".into(),
        description: "The composite signal (trend vs SMA20, SMA5/20 momentum, RSI brake) per symbol: Buy and StrongBuy held long at equal weight, Sell and StrongSell short if enabled, Hold flat.".into(),
        steps: vec![
            "每隔 rebalance_days 个交易日决定一次（默认每天）。".into(),
            "每只票取最近 60 根日线算复合分数：趋势 = 收盘价相对 20 日均线的偏离（±8% 为满分）占 40%；动量 = 5 日均线相对 20 日均线（±5% 为满分）占 35%；RSI(14) 反向刹车（越超卖越加分）占 25%。分数在 -1 到 1 之间。".into(),
            "评级：≥ 0.5 StrongBuy，≥ 0.2 Buy，-0.2 到 0.2 Hold，≤ -0.2 Sell，≤ -0.5 StrongSell。".into(),
            "Buy / StrongBuy 做多等权；short = 1 时 Sell / StrongSell 做空等权；Hold 权重 0 即清仓。多空都有时各占 gross 一半。".into(),
        ],
        reason_help: "reason 形如 score +0.31 (Buy), RSI 55：复合分数 0.31、评级 Buy，当天 RSI 55。".into(),
        params: vec![
            param("gross", "Gross exposure", 1.0, (0.1, 2.0), false, "Split half long, half short when both sides have names."),
            param("short", "Short the Sell names", 0.0, (0.0, 1.0), true, "1 = short Sell/StrongSell names (needs shorts allowed)."),
            param("rebalance_days", "Rebalance every (sessions)", 1.0, (1.0, 63.0), true, "1 = re-read the signal every session."),
        ],
    }
}

#[derive(Debug, Clone)]
pub struct SmaRsiBook {
    pub gross: f64,
    pub short: bool,
    pub rebalance_days: usize,
}

impl SmaRsiBook {
    pub fn from_params(p: &HashMap<String, f64>) -> Self {
        Self {
            gross: p["gross"],
            short: p["short"] >= 1.0,
            rebalance_days: count(p, "rebalance_days"),
        }
    }
}

impl PortfolioStrategy for SmaRsiBook {
    fn id(&self) -> &'static str {
        ID
    }

    fn lookback(&self) -> usize {
        60
    }

    fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
        if !is_rebalance_day(ctx.day_index, self.rebalance_days) {
            return None;
        }
        // (symbol, side: +1 long / −1 short / 0 flat, reason)
        let mut rows = Vec::new();
        for (sym, bars) in sorted(ctx.bars) {
            if bars.len() < MIN_BARS {
                continue;
            }
            let closes: Vec<f64> = bars.iter().map(|b| b.close).collect();
            let Some(sig) = signals::compute(&closes) else {
                continue;
            };
            let side = match sig.rating {
                Rating::Buy | Rating::StrongBuy => 1,
                Rating::Sell | Rating::StrongSell if self.short => -1,
                _ => 0,
            };
            let reason = format!(
                "score {:+.2} ({:?}), RSI {:.0}",
                sig.score, sig.rating, sig.rsi
            );
            rows.push((sym, side, reason));
        }
        if rows.is_empty() {
            return None; // nothing has 20 bars yet
        }
        let n_long = rows.iter().filter(|r| r.1 > 0).count();
        let n_short = rows.iter().filter(|r| r.1 < 0).count();
        let (g_long, g_short) = match (n_long > 0, n_short > 0) {
            (true, true) => (self.gross / 2.0, self.gross / 2.0),
            _ => (self.gross, self.gross),
        };
        Some(
            rows.into_iter()
                .map(|(sym, side, reason)| Target {
                    symbol: sym.clone(),
                    weight: match side {
                        1 => g_long / n_long as f64,
                        -1 => -g_short / n_short as f64,
                        _ => 0.0,
                    },
                    reason,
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

    #[test]
    fn buys_long_sells_short_holds_flat() {
        let up: Vec<f64> = (0..40).map(|i| 100.0 + i as f64).collect();
        let down: Vec<f64> = (0..40).map(|i| 200.0 - i as f64).collect();
        // Alternating 100/101: RSI 50, price on its SMA → Hold.
        let flat: Vec<f64> = (0..40).map(|i| 100.0 + (i % 2) as f64).collect();
        let (a, b, c) = (closes("UP", &up), closes("DN", &down), closes("FL", &flat));
        let young = closes("NEW", &[1.0; 5]);
        let bars: HashMap<Symbol, &[Bar]> = HashMap::from([
            (Symbol::from("UP"), &a[..]),
            (Symbol::from("DN"), &b[..]),
            (Symbol::from("FL"), &c[..]),
            (Symbol::from("NEW"), &young[..]),
        ]);
        let positions = HashMap::new();
        let ctx = StrategyContext {
            ts: 39 * 86_400_000,
            bars: &bars,
            positions: &positions,
            equity: 1.0,
            day_index: 0,
            max_gross: 1.0,
        };
        let weights = |s: &SmaRsiBook| -> Vec<(String, f64)> {
            s.targets(&ctx)
                .unwrap()
                .into_iter()
                .map(|t| (t.symbol.to_string(), t.weight))
                .collect()
        };
        let long_short = SmaRsiBook {
            gross: 1.0,
            short: true,
            rebalance_days: 1,
        };
        assert_eq!(
            weights(&long_short),
            [("DN".into(), -0.5), ("FL".into(), 0.0), ("UP".into(), 0.5)]
        );
        let long_only = SmaRsiBook {
            short: false,
            ..long_short.clone()
        };
        assert_eq!(
            weights(&long_only),
            [("DN".into(), 0.0), ("FL".into(), 0.0), ("UP".into(), 1.0)]
        );
        let book = long_only.targets(&ctx).unwrap();
        assert!(book[2].reason.starts_with("score +"), "{}", book[2].reason);
        assert!(
            book[2].reason.contains("Buy), RSI 100"),
            "{}",
            book[2].reason
        );

        let weekly = SmaRsiBook {
            rebalance_days: 5,
            ..long_only
        };
        let ctx3 = StrategyContext {
            day_index: 3,
            ..ctx
        };
        assert!(weekly.targets(&ctx3).is_none());
    }
}
