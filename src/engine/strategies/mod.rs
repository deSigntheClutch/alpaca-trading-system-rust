//! Whole-book strategies for the portfolio backtest (#117) and the registry the web
//! page builds its form from. Each strategy is a pure `PortfolioStrategy`: it reads a
//! `StrategyContext` and answers with target weights; `engine::portfolio` does the rest.
//!
//! A new strategy = a new file here with a `spec()` and a `from_params()`, one line in
//! `registry()` and one arm in `build()`. A `from_params()` that can refuse a
//! combination of params (one knob relative to another) returns a `Result`.

use std::collections::HashMap;

use crate::domain::portfolio::{ParamSpec, StrategySpec};
use crate::domain::types::{Bar, Symbol};
use crate::traits::PortfolioStrategy;

pub mod equal_weight;
pub mod momentum_rotation;
pub mod sma_rsi_book;
pub mod xs_momentum;

pub use equal_weight::EqualWeight;
pub use momentum_rotation::MomentumRotation;
pub use sma_rsi_book::SmaRsiBook;
pub use xs_momentum::XsMomentum;

/// Every strategy the API offers, with its knobs. The order is the dropdown's order
/// and the first entry is what the page selects by default, so the strategies that
/// pick a few names out of the pool come first and the control that buys every name
/// in it comes last.
pub fn registry() -> Vec<StrategySpec> {
    vec![
        momentum_rotation::spec(),
        xs_momentum::spec(),
        sma_rsi_book::spec(),
        equal_weight::spec(),
    ]
}

/// A built strategy and its params with every default filled in.
pub type Built = (Box<dyn PortfolioStrategy>, HashMap<String, f64>);

/// Build strategy `id` from `params`. Returns the strategy and the params with every
/// default filled in (echoed into the run config). Unknown ids, unknown keys, values
/// out of range and fractions for whole-number knobs are refused with a message the
/// page can show as is.
pub fn build(id: &str, params: &HashMap<String, f64>) -> Result<Built, String> {
    let specs = registry();
    let Some(spec) = specs.iter().find(|s| s.id == id) else {
        let known: Vec<&str> = specs.iter().map(|s| s.id.as_str()).collect();
        return Err(format!(
            "unknown strategy '{id}' (known: {})",
            known.join(", ")
        ));
    };
    let filled = fill_params(spec, params)?;
    let strategy: Box<dyn PortfolioStrategy> = match id {
        equal_weight::ID => Box::new(EqualWeight::from_params(&filled)),
        xs_momentum::ID => Box::new(XsMomentum::from_params(&filled)),
        sma_rsi_book::ID => Box::new(SmaRsiBook::from_params(&filled)),
        momentum_rotation::ID => Box::new(MomentumRotation::from_params(&filled)?),
        _ => unreachable!("every registry id has a build arm"),
    };
    Ok((strategy, filled))
}

fn fill_params(
    spec: &StrategySpec,
    given: &HashMap<String, f64>,
) -> Result<HashMap<String, f64>, String> {
    let mut unknown: Vec<&str> = given
        .keys()
        .filter(|k| !spec.params.iter().any(|p| &p.key == *k))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        let known: Vec<&str> = spec.params.iter().map(|p| p.key.as_str()).collect();
        return Err(format!(
            "unknown param {} for '{}' (known: {})",
            unknown.join(", "),
            spec.id,
            known.join(", ")
        ));
    }
    let mut out = HashMap::new();
    for p in &spec.params {
        let v = given.get(&p.key).copied().unwrap_or(p.default);
        if !v.is_finite() || v < p.min || v > p.max {
            return Err(format!(
                "{} must be between {} and {}, got {v}",
                p.key, p.min, p.max
            ));
        }
        if p.integer && v.fract() != 0.0 {
            return Err(format!("{} must be a whole number, got {v}", p.key));
        }
        out.insert(p.key.clone(), v);
    }
    Ok(out)
}

/// `ParamSpec` in one line.
fn param(
    key: &str,
    label: &str,
    default: f64,
    (min, max): (f64, f64),
    integer: bool,
    help: &str,
) -> ParamSpec {
    ParamSpec {
        key: key.into(),
        label: label.into(),
        default,
        min,
        max,
        integer,
        help: help.into(),
    }
}

/// A filled param as a count. `build` has already checked range and wholeness.
fn count(params: &HashMap<String, f64>, key: &str) -> usize {
    params[key] as usize
}

/// "Rebalance every N sessions", counted from the first decision day.
fn is_rebalance_day(day_index: usize, every: usize) -> bool {
    every <= 1 || day_index.is_multiple_of(every)
}

/// The context's symbols in name order, so a `HashMap`'s order never decides a tie.
fn sorted<'a>(bars: &'a HashMap<Symbol, &'a [Bar]>) -> Vec<(&'a Symbol, &'a [Bar])> {
    let mut v: Vec<(&Symbol, &[Bar])> = bars.iter().map(|(s, b)| (s, *b)).collect();
    v.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
    v
}

#[cfg(test)]
pub(crate) mod test_util {
    use crate::domain::types::{Bar, Symbol};

    /// Daily bars with these closes (open = close), oldest first.
    pub fn closes(sym: &str, cs: &[f64]) -> Vec<Bar> {
        cs.iter()
            .enumerate()
            .map(|(i, &c)| Bar {
                symbol: Symbol::from(sym),
                ts: i as i64 * 86_400_000,
                open: c,
                high: c,
                low: c,
                close: c,
                volume: 1.0,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_ids_build_with_defaults() {
        for spec in registry() {
            let (s, filled) = build(&spec.id, &HashMap::new()).unwrap();
            assert_eq!(s.id(), spec.id);
            assert_eq!(filled.len(), spec.params.len());
            for p in &spec.params {
                assert!(p.min <= p.default && p.default <= p.max, "{}", p.key);
            }
        }
    }

    #[test]
    fn build_refuses_bad_input_readably() {
        let err = |id: &str, kv: &[(&str, f64)]| {
            let params = kv.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            build(id, &params).err().unwrap()
        };
        assert!(err("nope", &[]).contains("unknown strategy 'nope'"));
        assert!(err("xs_momentum", &[("lookbak", 50.0)]).contains("unknown param lookbak"));
        assert!(err("xs_momentum", &[("top_n", 0.0)]).contains("top_n must be between 1 and 50"));
        assert!(err("xs_momentum", &[("lookback", 60.5)]).contains("whole number"));
        assert!(err("equal_weight", &[("gross", f64::NAN)]).contains("gross"));
        let (s, filled) = build(
            "xs_momentum",
            &HashMap::from([("lookback".to_string(), 60.0)]),
        )
        .unwrap();
        assert_eq!(filled["lookback"], 60.0);
        assert_eq!(filled["skip"], 21.0, "default filled in");
        assert_eq!(s.lookback(), 60 + 21 + 1);
    }

    #[test]
    fn rebalance_days() {
        assert!(is_rebalance_day(0, 21));
        assert!(!is_rebalance_day(20, 21));
        assert!(is_rebalance_day(42, 21));
        assert!(is_rebalance_day(7, 1));
    }
}
