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
use crate::traits::{PortfolioStrategy, StrategyContext, Target};

pub mod equal_weight;
pub mod momentum_guard;
pub mod momentum_rotation;
pub mod sma_rsi_book;
pub mod xs_momentum;

pub use equal_weight::EqualWeight;
pub use momentum_guard::MomentumGuard;
pub use momentum_rotation::MomentumRotation;
pub use sma_rsi_book::SmaRsiBook;
pub use xs_momentum::XsMomentum;

/// Every strategy the API offers, with its knobs. The order is the dropdown's order
/// and the first entry is what the page selects by default, so the strategies that
/// pick a few names out of the pool come first and the control that buys every name
/// in it comes last.
pub fn registry() -> Vec<StrategySpec> {
    vec![
        momentum_guard::spec(),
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
        momentum_guard::ID => Box::new(MomentumGuard::from_params(&filled)?),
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

// ---- shared by the hold-band momentum books (momentum_rotation, momentum_guard) ----
//
// Pure functions moved out of `momentum_rotation` so `momentum_guard` decides with
// the very same code: same eligibility, same regime read, same sizing. The
// differential test in `momentum_guard` pins that the two agree when the guard's
// extra signals are off.

/// The regime filter's index.
pub const REGIME_SYMBOL: &str = "SPY";
/// Sessions in the mean daily dollar volume.
pub const ADV_DAYS: usize = 20;
/// Largest believable close-to-close move inside the momentum window, as a ratio.
pub const MAX_DAILY_RATIO: f64 = 2.0;

const DAY_MS: f64 = 86_400_000.0;

/// The symbol's last `need` bars if it is eligible to be ranked today, else `None`:
/// (a) its last bar is today, (b) it has `need` bars, (c) they span no more than
/// `(need − 1) · 1.6 + 10` calendar days (a longer span is a long halt or a reused
/// ticker), (d) no close-to-close ratio inside them is outside
/// `[1 / MAX_DAILY_RATIO, MAX_DAILY_RATIO]`, (e) the mean `close · volume` of its last
/// `ADV_DAYS` bars is at least `min_dollar_volume_m` million (0 = off). `bars` is the
/// context slice, oldest first, all `ts <= today`.
fn eligible_window(
    bars: &[Bar],
    today: i64,
    need: usize,
    min_dollar_volume_m: f64,
) -> Option<&[Bar]> {
    // (a) fresh
    if bars.last()?.ts != today {
        return None;
    }
    // (b) enough history
    if bars.len() < need {
        return None;
    }
    let window = &bars[bars.len() - need..];
    // (c) contiguous
    let span_days = (today - window[0].ts) as f64 / DAY_MS;
    if span_days > (need - 1) as f64 * 1.6 + 10.0 {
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
    if min_dollar_volume_m > 0.0 {
        let recent = &bars[bars.len().saturating_sub(ADV_DAYS)..];
        let adv = recent.iter().map(|b| b.close * b.volume).sum::<f64>() / recent.len() as f64;
        if adv < min_dollar_volume_m * 1e6 {
            return None;
        }
    }
    Some(window)
}

/// Risk-on unless the filter is on (`regime_sma > 0`) and `REGIME_SYMBOL` is missing,
/// stale, short of history or not above its own `regime_sma`-day average. Missing
/// data counts as risk-off.
fn regime_risk_on(ctx: &StrategyContext, regime_sma: usize) -> bool {
    let n = regime_sma;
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

/// Held longs the context can see, by name, with their bars and current weight
/// (`qty · last close / equity`).
fn held_longs<'a>(ctx: &'a StrategyContext) -> Vec<(&'a Symbol, &'a [Bar], f64)> {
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
    held
}

fn target(symbol: &Symbol, weight: f64, reason: String) -> Target {
    Target {
        symbol: symbol.clone(),
        weight,
        reason,
    }
}

/// The hold-band book: exits at 0, entries in the order given, kept names last.
/// The budget is `min(1, max_gross)`. Kept names keep their weight (no
/// re-equalising); only kept names that drifted over the budget together are scaled
/// back to it. Each entry gets `min(budget / top_n, free / entries)`, so a new name is
/// 1/top_n of equity, or an equal share of what is free when that is less. Sizing
/// inside the budget keeps the engine from scaling the whole book (kept names
/// included) down to the cap.
fn hold_band_book(
    exits: Vec<Target>,
    mut kept: Vec<Target>,
    entries: Vec<(&Symbol, String)>,
    top_n: usize,
    max_gross: f64,
) -> Vec<Target> {
    let budget = max_gross.clamp(0.0, 1.0);
    let kept_sum: f64 = kept.iter().map(|t| t.weight).sum();
    if kept_sum > budget {
        for t in kept.iter_mut() {
            t.weight *= budget / kept_sum;
        }
    }
    let free = (budget - kept_sum.min(budget)).max(0.0);
    let entry_w = if entries.is_empty() {
        0.0
    } else {
        (budget / top_n as f64).min(free / entries.len() as f64)
    };
    let entries = entries
        .into_iter()
        .map(|(sym, reason)| target(sym, entry_w, reason));
    exits.into_iter().chain(entries).chain(kept).collect()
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
