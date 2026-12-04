//! `PortfolioStrategy` — the port a whole-book strategy implements (#117).
//!
//! Pure and sync on purpose: a strategy sees a `StrategyContext` (bars up to today,
//! the current book, equity) and answers with target **weights**, never share counts
//! and never an order. Turning weights into orders, capping gross exposure, refusing
//! shorts, filling at the next open: all of that is Rust in `engine::portfolio`, the
//! same way `guards::apply` sizes the single-symbol pipeline. A strategy therefore
//! cannot leak money by mistake and is unit-testable on canned bars with no ports.

use std::collections::HashMap;

use crate::domain::types::{Bar, Symbol};

/// Everything a strategy may look at on one decision day. Built by the engine so
/// that `bars` holds **only** bars with `ts <= ts`: no-look-ahead is a property of
/// the context, not something each strategy has to remember.
pub struct StrategyContext<'a> {
    /// Today's session, epoch millis. Decisions made now fill at the next open.
    pub ts: i64,
    /// Per symbol, oldest first, at most `lookback()` bars, all `ts <= today`. A
    /// symbol with no bar yet (listed later, or no data) is absent from the map.
    /// Slices into the engine's series, so building a day's context copies nothing.
    pub bars: &'a HashMap<Symbol, &'a [Bar]>,
    /// Signed quantity per symbol; negative is a short. Flat symbols are absent.
    pub positions: &'a HashMap<Symbol, f64>,
    /// Cash plus the signed market value of every position, at today's close.
    pub equity: f64,
    /// 0 on the first decision day, +1 per session since. For "rebalance every N".
    pub day_index: usize,
    /// The run's cap on Σ|weight| (`PortfolioConfig::max_gross`). The engine scales a
    /// book above it down as a whole, so a strategy that keeps some weights exactly
    /// as they are must size its other targets inside this budget.
    pub max_gross: f64,
}

/// One line of the target book: `weight` is the fraction of equity to hold in
/// `symbol` (0.2 = 20% long, -0.1 = 10% short). `reason` is shown on the page.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub symbol: Symbol,
    pub weight: f64,
    pub reason: String,
}

pub trait PortfolioStrategy: Send + Sync {
    /// Registry id, e.g. `xs_momentum`.
    fn id(&self) -> &'static str;
    /// Bars per symbol the strategy needs to decide; the engine fetches this many
    /// before the window as warm-up and passes at most this many in the context.
    fn lookback(&self) -> usize;
    /// The **whole** target book for today, or `None` to leave positions as they
    /// are. A symbol missing from `Some(book)` has target weight 0: it gets closed.
    fn targets(&self, ctx: &StrategyContext) -> Option<Vec<Target>>;
    /// Symbols the strategy must be able to see whatever the universe is (a regime
    /// filter's index, say). The web handler refuses a run whose symbol list lacks
    /// one, instead of letting the strategy silently decide without it.
    fn required_symbols(&self) -> Vec<Symbol> {
        Vec::new()
    }
}
