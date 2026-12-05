//! Wire DTOs for the portfolio backtest (#117): what `POST /api/portfolio/run`
//! takes and what a run returns. `#[derive(TS)]` generates the frontend types; run
//! `cargo test export_bindings` after changing anything here. Same rules as
//! `dto.rs`: plain `f64`/`String`, no domain types, because this is the browser's
//! shape of the data, not the engine's.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::domain::dto::Trade;

/// One tunable of a strategy, so the page can build a form from the registry
/// instead of hard-coding each strategy's knobs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct ParamSpec {
    /// Key used in `PortfolioRunRequest::params`.
    pub key: String,
    pub label: String,
    pub default: f64,
    pub min: f64,
    pub max: f64,
    /// Whole number expected (days, counts); the page renders a step of 1.
    pub integer: bool,
    pub help: String,
}

/// `GET /api/portfolio/strategies` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct StrategySpec {
    pub id: String,
    pub name: String,
    pub description: String,
    /// How the strategy decides, one step per line, written for the page's
    /// "how it decides" panel so the explanation lives next to the code.
    pub steps: Vec<String>,
    /// What a target's `reason` text means, so the day panel is readable.
    pub reason_help: String,
    pub params: Vec<ParamSpec>,
}

/// `GET /api/portfolio/universe` row: a symbol the file store has daily bars for,
/// with what `config/universe.csv` knows about it (empty when it is not listed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct UniverseSymbol {
    pub symbol: String,
    pub name: String,
    pub sector: String,
    /// First and last stored session, `YYYY-MM-DD`.
    pub first_day: String,
    pub last_day: String,
}

/// What the page POSTs. Either a trailing `days` window or `start`/`end`
/// (`YYYY-MM-DD`, end inclusive), as the single-symbol `RunRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PortfolioRunRequest {
    pub symbols: Vec<String>,
    /// Registry id (`StrategySpec::id`).
    pub strategy: String,
    /// Strategy knobs by `ParamSpec::key`; a missing key takes the spec's default.
    #[serde(default)]
    pub params: HashMap<String, f64>,
    #[serde(default)]
    pub days: Option<usize>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    pub starting_cash: f64,
    /// Commission per side, basis points of notional.
    pub fee_bps: f64,
    /// Fill offset against the trader, basis points of the open.
    pub slippage_bps: f64,
    /// Cap on Σ|weight|: 1.0 = fully invested, no leverage; 2.0 = 200% gross.
    pub max_gross: f64,
    /// Negative weights are allowed. When false they are clamped to 0 in Rust.
    pub allow_short: bool,
    /// Orders smaller than this fraction of equity are skipped, so a weight that
    /// drifts by a hair does not produce a fee-paying 0.3-share trade.
    #[serde(default = "default_min_trade_pct")]
    pub min_trade_pct: f64,
    /// Buy-and-hold series drawn beside the equity curve; `None` for none.
    #[serde(default = "default_benchmark")]
    pub benchmark: Option<String>,
    /// The monthly return the owner is aiming for; metrics count the months that
    /// reached it. Display only, nothing in the engine reads it.
    #[serde(default = "default_monthly_target")]
    pub monthly_target: f64,
    /// At most this many fills (one fill = one operation) per ISO week; orders over
    /// the cap are dropped with a note. `None` = no cap.
    #[serde(default)]
    #[ts(optional)]
    pub max_trades_per_week: Option<u32>,
    /// Research flag (#121). `Some(false)`: do not write the run file to the store.
    /// Absent or `true`: write it, as for every run before the flag existed.
    #[serde(default)]
    #[ts(optional)]
    pub persist: Option<bool>,
    /// Research flag (#121). `Some(false)`: the response carries empty `days` and
    /// `trades` (config and metrics are complete), for scripts that sweep many runs
    /// and read only the metrics. Absent or `true`: the full result.
    #[serde(default)]
    #[ts(optional)]
    pub detail: Option<bool>,
}

fn default_min_trade_pct() -> f64 {
    0.005
}
fn default_benchmark() -> Option<String> {
    Some("SPY".to_string())
}
fn default_monthly_target() -> f64 {
    0.10
}

/// Echo of everything that produced a result, so two runs can be compared.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PortfolioRunConfig {
    pub strategy: String,
    /// Every param, defaults filled in.
    pub params: HashMap<String, f64>,
    pub symbols: Vec<String>,
    /// Requested symbols with no bars in the window; they were left out.
    pub skipped_symbols: Vec<String>,
    pub starting_cash: f64,
    pub fee_bps: f64,
    pub slippage_bps: f64,
    pub max_gross: f64,
    pub allow_short: bool,
    pub min_trade_pct: f64,
    pub benchmark: Option<String>,
    pub monthly_target: f64,
    /// Echo of `PortfolioRunRequest::max_trades_per_week`. `#[serde(default)]` so run
    /// files written before the cap existed still load (as `None`).
    #[serde(default)]
    pub max_trades_per_week: Option<u32>,
    /// First and last decision day, `YYYY-MM-DD`.
    pub window_start: String,
    pub window_end: String,
    pub git_sha: String,
}

/// One holding at a day's close.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PositionSnap {
    pub symbol: String,
    /// Signed; negative is a short.
    pub qty: f64,
    /// Close used to mark it (the last known close if the symbol had no bar today).
    pub price: f64,
    /// `qty · price`, signed.
    pub value: f64,
    /// `value / equity`, signed.
    pub weight: f64,
    /// Average entry price of the open lots.
    pub avg_cost: f64,
    /// `(price − avg_cost) · qty`, so a short that fell is positive.
    pub unrealized_pnl: f64,
}

/// One simulated execution, listed on the day it happened (the open after the
/// decision). `reason` is the strategy's text for the target that caused it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct FillRecord {
    pub symbol: String,
    /// "Buy" | "Sell"
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub fee: f64,
    /// `qty · price`
    pub notional: f64,
    /// Decision day the order came from, epoch millis.
    pub decided_ts: i64,
    pub reason: String,
}

/// One session of the run: the x of the chart and everything the day panel shows
/// when the scrubber stops here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PortfolioDay {
    /// Session, epoch millis.
    pub ts: i64,
    /// Cash + Σ signed position value at the close.
    pub equity: f64,
    pub cash: f64,
    /// Σ|value| / equity
    pub gross_exposure: f64,
    /// Σ value / equity (longs minus shorts)
    pub net_exposure: f64,
    pub positions: Vec<PositionSnap>,
    /// Fills executed at this day's open.
    pub fills: Vec<FillRecord>,
    /// What the strategy decided at this close (targets that changed, symbols
    /// closed because their data ended, and the like). Empty when nothing changed.
    pub notes: Vec<String>,
    /// Benchmark buy-and-hold, scaled to `starting_cash` on the first day.
    pub benchmark_equity: Option<f64>,
}

/// Calendar-month return of the book and the benchmark, from the last equity of the
/// previous month (or the starting cash) to the last equity of this one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct MonthlyReturn {
    /// `YYYY-MM`
    pub month: String,
    pub ret: f64,
    pub benchmark_ret: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PortfolioMetrics {
    pub total_return: f64,
    /// Annualised from the first to the last session (252 sessions a year).
    pub cagr: f64,
    pub max_drawdown: f64,
    pub sharpe: f64,
    /// Closed round trips (per lot, FIFO, longs and shorts alike).
    pub num_trades: u32,
    pub win_rate: f64,
    pub profit_factor: Option<f64>,
    pub total_fees: f64,
    /// Σ|fill notional| over the run, divided by the mean equity: 2.0 means the whole
    /// book was turned over twice.
    pub turnover: f64,
    pub avg_gross_exposure: f64,
    pub benchmark_return: Option<f64>,
    pub monthly: Vec<MonthlyReturn>,
    pub best_month: f64,
    pub worst_month: f64,
    /// Months whose `ret >= monthly_target`, out of `monthly.len()`.
    pub months_hitting_target: u32,
    /// Fills in the busiest ISO week of the run (0 when nothing filled), to check a
    /// weekly trade cap against. 0 when read from a run file older than the field.
    #[serde(default)]
    pub max_trades_in_week: u32,
    /// Fills in the whole run (every sleeve's, for a sleeved run). 0 when read from a
    /// run file older than the field.
    #[serde(default)]
    pub fills: u32,
}

/// `GET /api/portfolio/runs/{id}` and the file in `data/portfolio/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PortfolioResult {
    pub run_id: String,
    /// Epoch millis.
    pub created_at: i64,
    pub config: PortfolioRunConfig,
    pub days: Vec<PortfolioDay>,
    /// FIFO lots across every symbol, longs and shorts; open lots marked at the
    /// last close, as in the single-symbol backtest.
    pub trades: Vec<Trade>,
    pub metrics: PortfolioMetrics,
}

/// `GET /api/portfolio/runs` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "frontend/src/bindings/")]
pub struct PortfolioRunSummary {
    pub run_id: String,
    pub created_at: i64,
    pub config: PortfolioRunConfig,
    pub total_return: f64,
    pub max_drawdown: f64,
}
