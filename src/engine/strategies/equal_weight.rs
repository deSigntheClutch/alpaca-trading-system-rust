//! `equal_weight`: every symbol with data gets `gross / n`, rebalanced every N
//! sessions. The control arm: if a clever strategy cannot beat this, it is not clever.

use std::collections::HashMap;

use crate::domain::portfolio::StrategySpec;
use crate::traits::{PortfolioStrategy, StrategyContext, Target};

use super::{count, is_rebalance_day, param, sorted};

pub const ID: &str = "equal_weight";

pub fn spec() -> StrategySpec {
    StrategySpec {
        id: ID.into(),
        name: "Equal weight".into(),
        description: "Hold every symbol at the same weight and rebalance back to equal every N sessions. The control: anything smarter has to beat this after fees.".into(),
        steps: vec![
            "第一天和之后每 rebalance_days 个交易日：有数据的每只票权重 = gross ÷ 票数。".into(),
            "其余日子不动，让仓位随价格漂移，到下一个调仓日再拉回等权。".into(),
            "这是对照组：任何更聪明的策略扣完费用后至少要赢过它。".into(),
        ],
        reason_help: "reason 形如 equal weight, 1/5 of 100% gross：5 只票各占总敞口 100% 的五分之一。".into(),
        params: vec![
            param("rebalance_days", "Rebalance every (sessions)", 21.0, (1.0, 252.0), true, "21 ≈ monthly, 63 ≈ quarterly."),
            param("gross", "Gross exposure", 1.0, (0.1, 2.0), false, "Sum of weights: 1.0 = fully invested."),
        ],
    }
}

#[derive(Debug, Clone)]
pub struct EqualWeight {
    pub rebalance_days: usize,
    pub gross: f64,
}

impl EqualWeight {
    pub fn from_params(p: &HashMap<String, f64>) -> Self {
        Self {
            rebalance_days: count(p, "rebalance_days"),
            gross: p["gross"],
        }
    }
}

impl PortfolioStrategy for EqualWeight {
    fn id(&self) -> &'static str {
        ID
    }

    fn lookback(&self) -> usize {
        1
    }

    fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>> {
        if !is_rebalance_day(ctx.day_index, self.rebalance_days) || ctx.bars.is_empty() {
            return None;
        }
        let n = ctx.bars.len();
        let w = self.gross / n as f64;
        Some(
            sorted(ctx.bars)
                .into_iter()
                .map(|(s, _)| Target {
                    symbol: s.clone(),
                    weight: w,
                    reason: format!("equal weight, 1/{n} of {:.0}% gross", self.gross * 100.0),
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
    fn equal_weights_on_rebalance_days_only() {
        let a = closes("A", &[1.0, 2.0]);
        let b = closes("B", &[3.0, 4.0]);
        let bars: HashMap<Symbol, &[Bar]> =
            HashMap::from([(Symbol::from("A"), &a[..]), (Symbol::from("B"), &b[..])]);
        let positions = HashMap::new();
        let s = EqualWeight {
            rebalance_days: 5,
            gross: 0.8,
        };
        let ctx = |day_index| StrategyContext {
            ts: 86_400_000,
            bars: &bars,
            positions: &positions,
            equity: 1.0,
            day_index,
            max_gross: 1.0,
        };
        let book = s.targets(&ctx(5)).unwrap();
        assert_eq!(book.len(), 2);
        assert_eq!(book[0].symbol, Symbol::from("A"));
        assert!(book.iter().all(|t| (t.weight - 0.4).abs() < 1e-12));
        assert_eq!(book[0].reason, "equal weight, 1/2 of 80% gross");
        assert!(s.targets(&ctx(3)).is_none());
    }
}
