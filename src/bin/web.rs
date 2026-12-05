//! Read-only dashboard API. Serves the persisted decision trail and backtest results
//! as JSON, and (in prod) the built SPA. It ONLY reads files — no broker, no orders,
//! no writes — so looking at the dashboard can never move money.
//!
//! Dev:  `cargo run --bin web` here + `npm run dev` in frontend/ (Next.js proxies /api).
//! Prod: `npm run build` in frontend/ (static export), then this bin serves frontend/out too.
//!
//! `GET /api/bars/{symbol}?timeframe=1Day&limit=500` serves the local bar store the
//! backfill writes. A crypto pair goes in the path URL-encoded: `/api/bars/BTC%2FUSD`.
//!
//! `POST /api/backtest/run` starts a backtest from the page (#50): the rule arm runs
//! to completion before the response, an LLM arm runs in the background and the page
//! polls `GET /api/backtest/runs/{id}/status`, then fetches `/api/backtest/runs/{id}`.
//! `GET /api/backtest/runs` lists every run, in flight or on disk. The run handler can
//! reach bar **files** and a model; it cannot reach the broker, by construction: the
//! only `BarSource` it constructs is `FileBars` and no Alpaca client exists in this
//! binary. An LLM run above `LLM_CALL_LIMIT` estimated calls is refused unless the
//! request carries `confirm: true`.
//!
//! `GET /api/screen?date=2026-06-02&top=8&window=60` runs the screener and the regime
//! read **as of that morning** against the bar files — the replay behind the page's
//! date box. `GET /api/reports`, `/api/reports/latest`, `/api/reports/{date}` serve
//! the written reports. Everything here reads files; nothing fetches.
//!
//! Portfolio backtest (#117): `GET /api/portfolio/strategies` (the registry, so the
//! page builds its form from it), `GET /api/portfolio/universe` (every symbol with a
//! daily bar file, joined with `config/universe.csv`), `POST /api/portfolio/run`
//! (runs synchronously on a blocking thread, persists, returns the whole
//! `PortfolioResult`; a request with `persist: false` writes no file and one with
//! `detail: false` gets empty `days`/`trades` but full metrics, for research sweeps;
//! a strategy param `sleeves` > 1 runs that many staggered copies of the strategy
//! as one merged account, see `sleeve_params`),
//! `GET /api/portfolio/runs` and `/api/portfolio/runs/{id}`. Pure
//! engine over bar files: no model, no broker, nothing that costs money.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;

use axum::extract::{FromRef, Path, Query};
use axum::routing::post;
use axum::{extract::State, routing::get, Json, Router};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;

use std::sync::Arc;

use alpaca_trading_system::domain::dto::{
    Arm, BacktestResult, EventRow, RunConfig, RunRequest, RunState, RunStatus, RunSummary,
};
use alpaca_trading_system::domain::portfolio::{
    PortfolioResult, PortfolioRunConfig, PortfolioRunRequest, PortfolioRunSummary, StrategySpec,
    UniverseSymbol,
};
use alpaca_trading_system::domain::report::{MorningReport, Regime, Screen};
use alpaca_trading_system::domain::types::{Bar, Symbol, Timeframe};
use alpaca_trading_system::domain::universe::Universe;
use alpaca_trading_system::engine::backtest::{self, BacktestConfig, RunStamp, Window};
use alpaca_trading_system::engine::portfolio::{self, PortfolioConfig};
use alpaca_trading_system::engine::regime;
use alpaca_trading_system::engine::screener::{self, ScreenerConfig};
use alpaca_trading_system::engine::strategies;
use alpaca_trading_system::infra::{AnthropicClient, Claude, NoLlm, SONNET};
use alpaca_trading_system::infra::{
    BacktestStore, BarFileStore, FileBars, PortfolioStore, ReportStore,
};
use alpaca_trading_system::traits::{LlmClient, PortfolioStrategy};
use axum::http::StatusCode;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};

/// Where the inputs live. v1 reads files the trading runs produce; swapping to a
/// Scylla read later means changing only these handlers.
#[derive(Clone)]
struct Paths {
    /// Directory of run files (`BacktestStore`).
    backtest: String,
    /// Directory of portfolio run files (`PortfolioStore`).
    portfolio: String,
    events: String,
    bars: String,
    reports: String,
    universe: String,
}

/// Everything the handlers share: file locations plus the in-flight run table.
#[derive(Clone)]
struct AppState {
    paths: Paths,
    runs: Runs,
}

impl FromRef<AppState> for Paths {
    fn from_ref(s: &AppState) -> Paths {
        s.paths.clone()
    }
}

impl FromRef<AppState> for Runs {
    fn from_ref(s: &AppState) -> Runs {
        s.runs.clone()
    }
}

/// Runs started through the API, by id. A finished run is also on disk; this table
/// is what answers `status` while it is still going and what remembers an error.
type Runs = Arc<Mutex<HashMap<String, RunEntry>>>;

struct RunEntry {
    status: RunStatus,
    summary: RunSummary,
    results: Option<Vec<BacktestResult>>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // `.env` for ANTHROPIC_API_KEY (LLM arms only); real env vars win.
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let paths = Paths {
        backtest: std::env::var("BACKTEST_STORE").unwrap_or_else(|_| "data/backtests".into()),
        portfolio: std::env::var("PORTFOLIO_STORE")
            .unwrap_or_else(|_| alpaca_trading_system::infra::portfolio_store::DEFAULT_DIR.into()),
        events: std::env::var("EVENTS_PATH").unwrap_or_else(|_| "events.jsonl".into()),
        bars: std::env::var("BAR_STORE").unwrap_or_else(|_| "data/bars".into()),
        reports: std::env::var("REPORT_STORE").unwrap_or_else(|_| "data/reports".into()),
        universe: std::env::var("UNIVERSE").unwrap_or_else(|_| "config/universe.csv".into()),
    };

    let state = AppState {
        paths,
        runs: Arc::new(Mutex::new(HashMap::new())),
    };
    let app = Router::new()
        .route("/api/backtest", get(get_backtest))
        .route("/api/backtest/run", post(post_run))
        .route("/api/backtest/runs", get(get_runs))
        .route("/api/backtest/runs/{id}", get(get_run))
        .route("/api/backtest/runs/{id}/status", get(get_run_status))
        .route("/api/portfolio/strategies", get(get_portfolio_strategies))
        .route("/api/portfolio/universe", get(get_portfolio_universe))
        .route("/api/portfolio/run", post(post_portfolio_run))
        .route("/api/portfolio/runs", get(get_portfolio_runs))
        .route("/api/portfolio/runs/{id}", get(get_portfolio_run))
        .route("/api/events", get(get_events))
        .route("/api/bars/{symbol}", get(get_bars))
        .route("/api/screen", get(get_screen))
        .route("/api/reports", get(get_report_dates))
        .route("/api/reports/latest", get(get_report_latest))
        .route("/api/reports/{date}", get(get_report))
        // Prod: same origin serves the built SPA. Missing out/ (dev, or before a
        // build) just 404s the fallback — the API routes still work.
        .fallback_service(ServeDir::new("frontend/out"))
        // Dev: Next.js serves the SPA on :3000 and proxies /api here; CORS stays
        // permissive so a direct cross-origin call still works.
        .layer(CorsLayer::permissive())
        .with_state(state);

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "dashboard API listening (read-only)");
    println!(
        "dashboard API : http://{addr}  (GET /api/backtest, POST /api/backtest/run, POST /api/portfolio/run, /api/portfolio/{{strategies,universe,runs}}, /api/events, /api/bars/{{symbol}})"
    );
    axum::serve(listener, app).await?;
    Ok(())
}

/// The newest run's results (every symbol), or an empty list before any run exists.
async fn get_backtest(State(p): State<Paths>) -> Json<Vec<BacktestResult>> {
    let latest = BacktestStore::new(&p.backtest)
        .latest()
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read backtest store");
            None
        });
    Json(latest.map(|r| r.results).unwrap_or_default())
}

async fn get_events(State(p): State<Paths>) -> Json<Vec<EventRow>> {
    Json(read_jsonl(&p.events))
}

#[derive(Deserialize)]
struct BarsQuery {
    /// `1Hour` | `1Day` | `1Week`; default daily.
    timeframe: Option<String>,
    /// Most recent N bars; default 500, which is two years of daily.
    limit: Option<usize>,
}

/// The stored bars for one symbol, oldest first. Read-only: a symbol with no file is
/// an empty list, never a fetch — the dashboard must not become a second backfill.
async fn get_bars(
    State(p): State<Paths>,
    Path(symbol): Path<String>,
    Query(q): Query<BarsQuery>,
) -> Json<Vec<Bar>> {
    let timeframe = match q.timeframe.as_deref().unwrap_or("1Day") {
        "1Hour" => Timeframe::Hour1,
        "1Week" => Timeframe::Week1,
        _ => Timeframe::Day1,
    };
    let limit = q.limit.unwrap_or(500);
    let store = BarFileStore::new(&p.bars);
    let mut all = store
        .read_all(&Symbol::from(symbol.as_str()), timeframe)
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, %symbol, "could not read bar file");
            Vec::new()
        });
    let skip = all.len().saturating_sub(limit);
    Json(all.split_off(skip))
}

/// Parse a JSON-lines file into `Vec<T>`. Missing file ⇒ empty vec (a fresh checkout
/// has no runs yet — not an error). A malformed line is skipped with a warning, never
/// fatal: a read-only viewer must not 500 because one row is bad.
fn read_jsonl<T: DeserializeOwned>(path: &str) -> Vec<T> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!(error = %e, path, "could not read jsonl");
            return Vec::new();
        }
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| match serde_json::from_str::<T>(l) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, "skipping malformed jsonl line");
                None
            }
        })
        .collect()
}

#[derive(Deserialize)]
struct ScreenQuery {
    /// The morning to replay, YYYY-MM-DD; default today. Only bars before this date
    /// are visible, exactly as a live run that morning would have seen.
    date: Option<NaiveDate>,
    top: Option<usize>,
    window: Option<usize>,
}

#[derive(Serialize)]
struct ScreenReply {
    date: NaiveDate,
    regime: Option<Regime>,
    screen: Screen,
}

/// Replay the screener as of `date` against the bar files. No network: a name with no
/// file is simply skipped, and the response says so in `screen.skipped`.
async fn get_screen(
    State(p): State<Paths>,
    Query(q): Query<ScreenQuery>,
) -> Result<Json<ScreenReply>, (StatusCode, String)> {
    let universe = Universe::load(&p.universe)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("universe: {e}")))?;
    let date = q.date.unwrap_or_else(|| chrono::Utc::now().date_naive());
    let as_of = date
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp_millis();
    let bars = Arc::new(FileBars::new(Arc::new(BarFileStore::new(&p.bars))));
    let cfg = ScreenerConfig {
        top_n: q.top.unwrap_or(8),
        bar_window: q.window.unwrap_or(60),
        as_of: Some(as_of),
        ..Default::default()
    };
    let spy = Symbol::from(regime::DEFAULT_SYMBOL);
    let (regime, screen) = tokio::join!(
        regime::regime(&*bars, &spy, regime::DEFAULT_WINDOW, Some(as_of)),
        screener::screen(bars.clone(), &universe, &cfg),
    );
    Ok(Json(ScreenReply {
        date,
        regime: regime.unwrap_or_default(),
        screen,
    }))
}

async fn get_report_dates(State(p): State<Paths>) -> Json<Vec<NaiveDate>> {
    Json(ReportStore::new(&p.reports).dates().unwrap_or_default())
}

async fn get_report_latest(State(p): State<Paths>) -> Result<Json<MorningReport>, StatusCode> {
    ReportStore::new(&p.reports)
        .latest()
        .ok()
        .flatten()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn get_report(
    State(p): State<Paths>,
    Path(date): Path<NaiveDate>,
) -> Result<Json<MorningReport>, StatusCode> {
    ReportStore::new(&p.reports)
        .read(date)
        .ok()
        .flatten()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

// ---------------------------------------------------------------------------------
// Backtest run API (#50)

type ApiError = (StatusCode, Json<Value>);

fn bad(status: StatusCode, msg: impl Into<String>) -> ApiError {
    (status, Json(json!({ "error": msg.into() })))
}

/// How many LLM calls a request would make, so the page can be told before paying.
/// A date range is estimated at five sessions a week.
fn estimate_calls(req: &RunRequest, window: Window) -> usize {
    let days = match window {
        Window::Days(d) => d,
        Window::Range { start, end } => ((end - start) / 86_400_000).max(0) as usize * 5 / 7,
    };
    req.symbols.len() * days * req.arm.calls_per_day(1)
}

/// The run window from a request's `days` or `start`/`end` (`YYYY-MM-DD`, end
/// inclusive). Shared by the single-symbol and the portfolio run endpoints.
fn parse_window(
    days: Option<usize>,
    start: Option<&str>,
    end: Option<&str>,
) -> Result<Window, ApiError> {
    match (days, start, end) {
        (Some(d), None, None) if (1..=5000).contains(&d) => Ok(Window::Days(d)),
        (Some(_), None, None) => Err(bad(StatusCode::BAD_REQUEST, "days must be 1..=5000")),
        (None, Some(s), Some(e)) => {
            let day = |t: &str| {
                t.parse::<NaiveDate>()
                    .map_err(|_| bad(StatusCode::BAD_REQUEST, format!("bad date '{t}'")))
            };
            let (s, e) = (day(s)?, day(e)?);
            if e < s {
                return Err(bad(StatusCode::BAD_REQUEST, "end is before start"));
            }
            let ms = |d: NaiveDate| {
                d.and_hms_opt(0, 0, 0)
                    .expect("midnight")
                    .and_utc()
                    .timestamp_millis()
            };
            // `end` is inclusive in the request, exclusive in the window.
            Ok(Window::Range {
                start: ms(s),
                end: ms(e) + 86_400_000,
            })
        }
        _ => Err(bad(
            StatusCode::BAD_REQUEST,
            "give either days or start and end",
        )),
    }
}

/// The model an LLM arm will call, or `None` for the rule arm. Built here, from the
/// web server's own environment: the page never sees a key.
enum Model {
    None,
    Claude(Arc<Claude>),
}

#[derive(Serialize)]
struct RunStarted {
    run_id: String,
}

/// Start a run. Validates, estimates the LLM cost and refuses to pay without
/// `confirm`, registers the run, then runs it: the rule arm is awaited (it takes
/// milliseconds, so the page's first status poll already sees `done`), an LLM arm is
/// left running and polled.
async fn post_run(
    State(s): State<AppState>,
    Json(req): Json<RunRequest>,
) -> Result<Json<RunStarted>, ApiError> {
    if req.symbols.is_empty() {
        return Err(bad(StatusCode::BAD_REQUEST, "at least one symbol"));
    }
    if req.starting_cash.is_nan() || req.starting_cash <= 0.0 {
        return Err(bad(
            StatusCode::BAD_REQUEST,
            "starting_cash must be positive",
        ));
    }
    let window = parse_window(req.days, req.start.as_deref(), req.end.as_deref())?;

    let (model, model_id, adapter) = match req.arm {
        Arm::Rule => (Model::None, String::new(), String::new()),
        Arm::Llm | Arm::LlmDebate => {
            let key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_default();
            if key.is_empty() {
                return Err(bad(
                    StatusCode::BAD_REQUEST,
                    "an LLM arm needs ANTHROPIC_API_KEY on the web server; the rule arm needs no key",
                ));
            }
            let claude = Claude::new(Arc::new(AnthropicClient::new(key)), SONNET);
            (
                Model::Claude(Arc::new(claude)),
                SONNET.to_string(),
                "anthropic".to_string(),
            )
        }
    };

    let estimate = estimate_calls(&req, window);
    let limit: usize = std::env::var("LLM_CALL_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    if estimate > limit && !req.confirm {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("this run would make about {estimate} LLM calls (limit {limit}); resend with confirm: true"),
                "estimate": estimate,
                "limit": limit,
            })),
        ));
    }

    let cfg = BacktestConfig {
        arm: req.arm,
        model: model_id.clone(),
        adapter: adapter.clone(),
        starting_cash: req.starting_cash,
        // One clip is the whole account: the page compares against a fully invested
        // benchmark, so the strategy gets the same capital to deploy.
        max_notional: Decimal::from_f64_retain(req.starting_cash).unwrap_or_default(),
        days: 0, // set per symbol from the window
        debate_rounds: 1,
        fee_bps: req.fee_bps,
        slippage_bps: req.slippage_bps,
    };
    let stamp = RunStamp::new(req.symbols.clone(), req.context_symbols.clone());
    let run_id = stamp.run_id.clone();
    let summary = RunSummary {
        run_id: run_id.clone(),
        created_at: chrono::Utc::now().timestamp_millis(),
        config: RunConfig {
            arm: req.arm,
            model: model_id,
            adapter,
            fee_bps: req.fee_bps,
            slippage_bps: req.slippage_bps,
            starting_cash: req.starting_cash,
            window_start: req.start.clone().unwrap_or_default(),
            window_end: req.end.clone().unwrap_or_default(),
            symbols: req.symbols.clone(),
            context_symbols: req.context_symbols.clone(),
            git_sha: backtest::git_sha().to_string(),
            error_days: 0,
        },
    };
    s.runs.lock().unwrap().insert(
        run_id.clone(),
        RunEntry {
            status: RunStatus {
                run_id: run_id.clone(),
                state: RunState::Queued,
                progress: Some(0.0),
                message: "queued".into(),
            },
            summary,
            results: None,
        },
    );

    // Read-only by construction: the only bar source this task can touch is the
    // file store, and there is no broker in this binary.
    let bars = Arc::new(FileBars::new(Arc::new(BarFileStore::new(&s.paths.bars))));
    let store_dir = s.paths.backtest.clone();
    let runs = s.runs.clone();
    let id = run_id.clone();
    let handle = tokio::spawn(async move {
        set_status(&runs, &id, RunState::Running, Some(0.0), "running");
        let progress = {
            let (runs, id) = (runs.clone(), id.clone());
            move |f: f64| set_status(&runs, &id, RunState::Running, Some(f), "running")
        };
        let outcome = match &model {
            Model::None => {
                backtest::run_many(&*bars, &NoLlm, &cfg, &stamp, window, &progress).await
            }
            Model::Claude(c) => {
                let llm: &dyn LlmClient = &**c;
                backtest::run_many(&*bars, &llm, &cfg, &stamp, window, &progress).await
            }
        };
        match outcome {
            Ok(results) => {
                if let Err(e) = BacktestStore::new(&store_dir).write(&results) {
                    tracing::warn!(error = %e, run = %id, "could not persist run");
                }
                let mut map = runs.lock().unwrap();
                if let Some(entry) = map.get_mut(&id) {
                    entry.summary.config = results
                        .first()
                        .map(|r| r.config.clone())
                        .unwrap_or_else(|| entry.summary.config.clone());
                    entry.results = Some(results);
                    entry.status.state = RunState::Done;
                    entry.status.progress = Some(1.0);
                    entry.status.message = "done".into();
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, run = %id, "run failed");
                set_status(&runs, &id, RunState::Error, None, e.to_string());
            }
        }
    });
    if req.arm == Arm::Rule {
        let _ = handle.await;
    }
    Ok(Json(RunStarted { run_id }))
}

fn set_status(
    runs: &Runs,
    id: &str,
    state: RunState,
    progress: Option<f64>,
    msg: impl Into<String>,
) {
    if let Some(entry) = runs.lock().unwrap().get_mut(id) {
        entry.status.state = state;
        entry.status.progress = progress;
        entry.status.message = msg.into();
    }
}

/// Every run: in flight (from the table) and on disk (from the store), newest first.
async fn get_runs(State(s): State<AppState>) -> Json<Vec<RunSummary>> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<RunSummary> = s
        .runs
        .lock()
        .unwrap()
        .values()
        .map(|e| e.summary.clone())
        .collect();
    out.iter().for_each(|r| {
        seen.insert(r.run_id.clone());
    });
    for r in BacktestStore::new(&s.paths.backtest)
        .list()
        .unwrap_or_default()
    {
        if seen.insert(r.run_id.clone()) {
            out.push(r);
        }
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.created_at));
    Json(out)
}

async fn get_run_status(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RunStatus>, ApiError> {
    if let Some(e) = s.runs.lock().unwrap().get(&id) {
        return Ok(Json(e.status.clone()));
    }
    match BacktestStore::new(&s.paths.backtest).read(&id) {
        Ok(Some(_)) => Ok(Json(RunStatus {
            run_id: id,
            state: RunState::Done,
            progress: Some(1.0),
            message: "done".into(),
        })),
        _ => Err(bad(StatusCode::NOT_FOUND, "no such run")),
    }
}

async fn get_run(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<BacktestResult>>, ApiError> {
    if let Some(e) = s.runs.lock().unwrap().get(&id) {
        return match (&e.results, e.status.state) {
            (Some(r), _) => Ok(Json(r.clone())),
            (None, RunState::Error) => Err(bad(
                StatusCode::INTERNAL_SERVER_ERROR,
                e.status.message.clone(),
            )),
            (None, _) => Err(bad(StatusCode::CONFLICT, "still running")),
        };
    }
    match BacktestStore::new(&s.paths.backtest).read(&id) {
        Ok(Some(r)) => Ok(Json(r.results)),
        _ => Err(bad(StatusCode::NOT_FOUND, "no such run")),
    }
}

// ---------------------------------------------------------------------------------
// Portfolio backtest API (#117)

async fn get_portfolio_strategies() -> Json<Vec<StrategySpec>> {
    Json(strategies::registry())
}

/// Every symbol with a daily bar file, sorted, with its name and sector from the
/// universe file (empty when it is not listed there) and its stored span.
async fn get_portfolio_universe(
    State(p): State<Paths>,
) -> Result<Json<Vec<UniverseSymbol>>, ApiError> {
    tokio::task::spawn_blocking(move || universe_rows(&p))
        .await
        .map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Json)
        .map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, format!("bar store: {e}")))
}

fn universe_rows(p: &Paths) -> std::io::Result<Vec<UniverseSymbol>> {
    let store = BarFileStore::new(&p.bars);
    let universe = Universe::load(&p.universe)
        .map_err(|e| tracing::warn!(error = %e, "universe file unreadable; names left empty"))
        .ok();
    let mut out = Vec::new();
    for sym in store.list_symbols(Timeframe::Day1)? {
        // The sidecar knows the span; without one, read the file.
        let span = match store.meta(&sym, Timeframe::Day1) {
            Some(m) => Some((m.first_ts, m.last_ts)),
            None => {
                let bars = store.read_all(&sym, Timeframe::Day1)?;
                bars.first().zip(bars.last()).map(|(a, b)| (a.ts, b.ts))
            }
        };
        let Some((first, last)) = span else { continue }; // empty file
        let inst = universe.as_ref().and_then(|u| u.get(&sym));
        out.push(UniverseSymbol {
            symbol: sym.to_string(),
            name: inst.map(|i| i.name.clone()).unwrap_or_default(),
            sector: inst.map(|i| i.sector.clone()).unwrap_or_default(),
            first_day: backtest::day_string(first),
            last_day: backtest::day_string(last),
        });
    }
    Ok(out)
}

/// Check what the engine cannot: shapes and ranges of the request. Returns the
/// symbol list normalised (trimmed, upper-case, deduplicated, in request order).
fn validate_portfolio(req: &PortfolioRunRequest) -> Result<Vec<String>, ApiError> {
    let mut symbols: Vec<String> = Vec::new();
    for s in &req.symbols {
        let s = s.trim().to_ascii_uppercase();
        if !s.is_empty() && !symbols.contains(&s) {
            symbols.push(s);
        }
    }
    let fail = |msg: String| Err(bad(StatusCode::BAD_REQUEST, msg));
    if symbols.is_empty() {
        return fail("at least one symbol".into());
    }
    if symbols.len() > 1000 {
        return fail("at most 1000 symbols".into());
    }
    if !req.starting_cash.is_finite() || req.starting_cash <= 0.0 {
        return fail("starting_cash must be positive".into());
    }
    if !(0.1..=3.0).contains(&req.max_gross) {
        return fail("max_gross must be between 0.1 and 3.0".into());
    }
    for (name, v, max) in [
        ("fee_bps", req.fee_bps, 1000.0),
        ("slippage_bps", req.slippage_bps, 1000.0),
        ("min_trade_pct", req.min_trade_pct, 0.5),
    ] {
        if !(0.0..=max).contains(&v) {
            return fail(format!("{name} must be between 0 and {max}"));
        }
    }
    if !req.monthly_target.is_finite() {
        return fail("monthly_target must be a number".into());
    }
    if let Some(n) = req.max_trades_per_week {
        if !(1..=1000).contains(&n) {
            return fail("max_trades_per_week must be between 1 and 1000".into());
        }
    }
    Ok(symbols)
}

/// A symbol the strategy reads regardless of the universe (a regime index) must be in
/// the list; without it the strategy would decide on missing data (momentum_rotation
/// would sit in cash the whole run). The 400 message, or `None` when all are there.
fn missing_required(strategy: &dyn PortfolioStrategy, symbols: &[String]) -> Option<String> {
    let need = strategy
        .required_symbols()
        .into_iter()
        .find(|need| !symbols.iter().any(|s| s == need.as_str()))?;
    Some(format!(
        "strategy {} needs {need} in the symbols list (it reads that symbol's bars whatever the universe is; add it, or change the params that use it)",
        strategy.id()
    ))
}

/// The params of each sleeve (#121), from the base strategy's filled params. `sleeves`
/// absent or 1: the base params alone. K > 1: K copies whose `offset` is
/// `(offset + i · rebalance_days / K) % rebalance_days` for i in 0..K, so the sleeves'
/// rebalance days are spread evenly over the cycle. A strategy without `offset` and
/// `rebalance_days` cannot be staggered: the error is the 400 message.
fn sleeve_params(filled: &HashMap<String, f64>) -> Result<Vec<HashMap<String, f64>>, String> {
    let k = filled.get("sleeves").map_or(1, |v| *v as usize);
    if k <= 1 {
        return Ok(vec![filled.clone()]);
    }
    let (Some(&offset), Some(&every)) = (filled.get("offset"), filled.get("rebalance_days")) else {
        return Err(format!(
            "sleeves {k} needs a strategy with offset and rebalance_days params, to stagger the sleeves"
        ));
    };
    let (offset, every) = (offset as usize, every as usize);
    Ok((0..k)
        .map(|i| {
            let mut p = filled.clone();
            p.insert("offset".into(), ((offset + i * every / k) % every) as f64);
            p
        })
        .collect())
}

/// Run a portfolio backtest to completion and return it. It is pure CPU over bar
/// files (no model calls), a few hundred milliseconds for a large universe, so it
/// runs on a blocking thread and the page simply awaits the response.
async fn post_portfolio_run(
    State(p): State<Paths>,
    Json(req): Json<PortfolioRunRequest>,
) -> Result<Json<PortfolioResult>, ApiError> {
    let symbols = validate_portfolio(&req)?;
    let (strategy, params) = strategies::build(&req.strategy, &req.params)
        .map_err(|e| bad(StatusCode::BAD_REQUEST, e))?;
    if let Some(msg) = missing_required(strategy.as_ref(), &symbols) {
        return Err(bad(StatusCode::BAD_REQUEST, msg));
    }
    // One strategy per sleeve; a single sleeve is the base strategy itself. The echoed
    // config keeps the base params (the base offset and the sleeve count).
    let per_sleeve = sleeve_params(&params).map_err(|e| bad(StatusCode::BAD_REQUEST, e))?;
    let sleeves: Vec<Box<dyn PortfolioStrategy>> = if per_sleeve.len() == 1 {
        vec![strategy]
    } else {
        per_sleeve
            .iter()
            .map(|p| strategies::build(&req.strategy, p).map(|(s, _)| s))
            .collect::<Result<_, _>>()
            .map_err(|e| bad(StatusCode::BAD_REQUEST, e))?
    };
    let window = parse_window(req.days, req.start.as_deref(), req.end.as_deref())?;
    let benchmark = req
        .benchmark
        .as_deref()
        .map(|b| b.trim().to_ascii_uppercase())
        .filter(|b| !b.is_empty());
    let cfg = PortfolioConfig {
        starting_cash: req.starting_cash,
        fee_bps: req.fee_bps,
        slippage_bps: req.slippage_bps,
        max_gross: req.max_gross,
        allow_short: req.allow_short,
        min_trade_pct: req.min_trade_pct,
        monthly_target: req.monthly_target,
        max_trades_per_week: req.max_trades_per_week,
    };
    // Research flags (#121): absent means the behaviour every caller had before.
    let persist = req.persist != Some(false);
    let detail = req.detail != Some(false);

    let result = tokio::task::spawn_blocking(move || -> Result<PortfolioResult, ApiError> {
        let io =
            |e: std::io::Error| bad(StatusCode::INTERNAL_SERVER_ERROR, format!("bar store: {e}"));
        // The file store only: a symbol with no file is an empty series, which the
        // engine reports as skipped. Nothing here can fetch or trade.
        let store = BarFileStore::new(&p.bars);
        let mut bars = HashMap::with_capacity(symbols.len());
        for s in &symbols {
            let sym = Symbol::from(s.as_str());
            let series = store.read_all(&sym, Timeframe::Day1).map_err(io)?;
            bars.insert(sym, series);
        }
        let bench_bars = match &benchmark {
            Some(b) => store
                .read_all(&Symbol::from(b.as_str()), Timeframe::Day1)
                .map_err(io)?,
            None => Vec::new(),
        };
        let bench = (!bench_bars.is_empty()).then_some(bench_bars.as_slice());

        let refs: Vec<&dyn PortfolioStrategy> = sleeves.iter().map(|s| s.as_ref()).collect();
        let run = portfolio::run_portfolio_sleeves(&bars, &refs, &cfg, window, bench);
        if run.days.is_empty() {
            return Err(bad(
                StatusCode::BAD_REQUEST,
                "none of the symbols has a daily bar in that window",
            ));
        }
        let mut result = PortfolioResult {
            run_id: backtest::new_run_id(),
            created_at: chrono::Utc::now().timestamp_millis(),
            config: PortfolioRunConfig {
                strategy: sleeves[0].id().to_string(),
                params,
                symbols,
                skipped_symbols: run.skipped_symbols,
                starting_cash: cfg.starting_cash,
                fee_bps: cfg.fee_bps,
                slippage_bps: cfg.slippage_bps,
                max_gross: cfg.max_gross,
                allow_short: cfg.allow_short,
                min_trade_pct: cfg.min_trade_pct,
                benchmark,
                monthly_target: cfg.monthly_target,
                max_trades_per_week: cfg.max_trades_per_week,
                window_start: backtest::day_string(run.window.0),
                window_end: backtest::day_string(run.window.1),
                git_sha: backtest::git_sha().to_string(),
            },
            days: run.days,
            trades: run.trades,
            metrics: run.metrics,
        };
        if persist {
            if let Err(e) = PortfolioStore::new(&p.portfolio).write(&result) {
                tracing::warn!(error = %e, run = %result.run_id, "could not persist portfolio run");
            }
        }
        if !detail {
            // Metrics were computed from the full days above; only the payload shrinks.
            result.days.clear();
            result.trades.clear();
        }
        Ok(result)
    })
    .await
    .map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    tracing::info!(
        run = %result.run_id,
        strategy = %result.config.strategy,
        days = result.days.len(),
        total_return = result.metrics.total_return,
        "portfolio run done"
    );
    Ok(Json(result))
}

async fn get_portfolio_runs(State(p): State<Paths>) -> Json<Vec<PortfolioRunSummary>> {
    Json(
        PortfolioStore::new(&p.portfolio)
            .list()
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not list portfolio runs");
                Vec::new()
            }),
    )
}

async fn get_portfolio_run(
    State(p): State<Paths>,
    Path(id): Path<String>,
) -> Result<Json<PortfolioResult>, ApiError> {
    match PortfolioStore::new(&p.portfolio).read(&id) {
        Ok(Some(r)) => Ok(Json(r)),
        Ok(None) => Err(bad(StatusCode::NOT_FOUND, "no such run")),
        Err(e) => Err(bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(extra: Value) -> PortfolioRunRequest {
        let mut v = json!({
            "symbols": ["aapl", "SPY"],
            "strategy": "momentum_rotation",
            "starting_cash": 100000.0,
            "fee_bps": 5.0,
            "slippage_bps": 5.0,
            "max_gross": 1.0,
            "allow_short": false,
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn max_trades_per_week_must_be_1_to_1000_when_given() {
        assert!(
            validate_portfolio(&request(json!({}))).is_ok(),
            "absent = no cap"
        );
        for ok in [1, 10, 1000] {
            let r = request(json!({ "max_trades_per_week": ok }));
            assert!(validate_portfolio(&r).is_ok(), "{ok}");
        }
        for out in [0, 1001] {
            let r = request(json!({ "max_trades_per_week": out }));
            let (status, body) = validate_portfolio(&r).unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body.0["error"], "max_trades_per_week must be between 1 and 1000",
                "{out}"
            );
        }
    }

    #[test]
    fn a_strategy_that_needs_spy_is_refused_without_it() {
        let on = HashMap::from([("regime_sma".to_string(), 200.0)]);
        let (s, _) = strategies::build("momentum_rotation", &on).unwrap();
        let syms = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let msg = missing_required(s.as_ref(), &syms(&["AAPL", "MSFT"])).unwrap();
        assert!(
            msg.starts_with("strategy momentum_rotation needs SPY in the symbols list"),
            "{msg}"
        );
        assert_eq!(missing_required(s.as_ref(), &syms(&["AAPL", "SPY"])), None);
        // Regime filter off, which is the default: SPY is not required.
        let (s, _) = strategies::build("momentum_rotation", &HashMap::new()).unwrap();
        assert_eq!(missing_required(s.as_ref(), &syms(&["AAPL"])), None);
        // The normalised list from validate_portfolio is what gets checked.
        let symbols = validate_portfolio(&request(json!({}))).unwrap();
        assert_eq!(symbols, ["AAPL", "SPY"]);
    }

    /// Run files in `dir`, sorted (none when the directory does not exist).
    fn run_files(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    #[tokio::test]
    async fn persist_false_writes_no_file_and_detail_false_sends_metrics_only() {
        let root = std::env::temp_dir().join(format!(
            "web_portfolio_flags_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (bars_dir, runs_dir) = (root.join("bars"), root.join("runs"));
        // Three trending names on 80 weekdays, written as the backfill would.
        let store = BarFileStore::new(&bars_dir);
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let days: Vec<i64> = start
            .iter_days()
            .filter(|d| chrono::Datelike::weekday(d).num_days_from_monday() < 5)
            .take(80)
            .map(|d| d.and_hms_opt(5, 0, 0).unwrap().and_utc().timestamp_millis())
            .collect();
        for (sym, g) in [("AAA", 1.01), ("BBB", 1.004), ("CCC", 0.998)] {
            let sym = Symbol::from(sym);
            let series: Vec<Bar> = days
                .iter()
                .enumerate()
                .map(|(i, &ts)| {
                    let c = 100.0 * f64::powi(g, i as i32);
                    Bar {
                        symbol: sym.clone(),
                        ts,
                        open: c,
                        high: c,
                        low: c,
                        close: c,
                        volume: 1_000_000.0,
                    }
                })
                .collect();
            store.append(&sym, Timeframe::Day1, &series).unwrap();
        }
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let paths = Paths {
            backtest: s(&root.join("backtests")),
            portfolio: s(&runs_dir),
            events: s(&root.join("events.jsonl")),
            bars: s(&bars_dir),
            reports: s(&root.join("reports")),
            universe: s(&root.join("universe.csv")),
        };
        let post = |flags: Value| {
            let mut v = json!({
                "symbols": ["AAA", "BBB", "CCC"],
                "strategy": "momentum_rotation",
                "params": { "lookback": 20, "skip": 0, "top_n": 2, "hold_rank": 2 },
                "days": 40,
                "benchmark": null,
            });
            for (k, x) in flags.as_object().unwrap() {
                v[k] = x.clone();
            }
            post_portfolio_run(State(paths.clone()), Json(request(v)))
        };

        // Absent flags: written, full payload.
        let Json(full) = post(json!({})).await.unwrap();
        assert_eq!(full.days.len(), 40);
        assert!(!full.trades.is_empty());
        assert_eq!(run_files(&runs_dir), [format!("{}.json", full.run_id)]);

        // persist false: same run, nothing new on disk.
        let Json(quiet) = post(json!({ "persist": false })).await.unwrap();
        assert_eq!(quiet.days, full.days);
        assert_eq!(run_files(&runs_dir).len(), 1);

        // detail false (and persist false): empty days and trades, complete metrics
        // and config.
        let Json(slim) = post(json!({ "persist": false, "detail": false }))
            .await
            .unwrap();
        assert!(slim.days.is_empty() && slim.trades.is_empty());
        assert_eq!(slim.metrics, full.metrics);
        assert_eq!(slim.config.window_start, full.config.window_start);
        assert_eq!(slim.config.params, full.config.params);
        assert_eq!(run_files(&runs_dir).len(), 1);

        // detail false alone: the response is slim, the stored file is the full run.
        let Json(slim) = post(json!({ "detail": false })).await.unwrap();
        assert!(slim.days.is_empty());
        let stored = PortfolioStore::new(&runs_dir)
            .read(&slim.run_id)
            .unwrap()
            .unwrap();
        // Compared by shape: a JSON round trip may move an f64 by one ulp.
        assert_eq!(stored.days.len(), full.days.len());
        assert_eq!(stored.trades.len(), full.trades.len());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sleeve_offsets_are_spread_over_the_cycle() {
        let p = |kv: &[(&str, f64)]| -> HashMap<String, f64> {
            kv.iter().map(|(k, v)| (k.to_string(), *v)).collect()
        };
        let offsets = |kv: &[(&str, f64)]| -> Vec<f64> {
            sleeve_params(&p(kv))
                .unwrap()
                .iter()
                .map(|q| q["offset"])
                .collect()
        };
        // (offset + i · rebalance_days / sleeves) % rebalance_days
        let base = [("rebalance_days", 20.0), ("sleeves", 4.0)];
        assert_eq!(
            offsets(&[base[0], base[1], ("offset", 3.0)]),
            [3.0, 8.0, 13.0, 18.0]
        );
        assert_eq!(
            offsets(&[base[0], base[1], ("offset", 15.0)]),
            [15.0, 0.0, 5.0, 10.0]
        );
        assert_eq!(
            offsets(&[("rebalance_days", 10.0), ("sleeves", 2.0), ("offset", 7.0)]),
            [7.0, 2.0]
        );
        // Everything else is the base params, sleeves included.
        let all = sleeve_params(&p(&[base[0], base[1], ("offset", 3.0), ("top_n", 3.0)])).unwrap();
        assert!(all
            .iter()
            .all(|q| q["top_n"] == 3.0 && q["sleeves"] == 4.0 && q.len() == 4));
        // One sleeve, or no sleeves param: the base params alone.
        let one = p(&[("offset", 3.0), ("sleeves", 1.0)]);
        assert_eq!(sleeve_params(&one).unwrap(), std::slice::from_ref(&one));
        assert_eq!(sleeve_params(&p(&[("top_n", 3.0)])).unwrap().len(), 1);
        // A strategy that cannot be staggered.
        let e = sleeve_params(&p(&[("sleeves", 2.0), ("rebalance_days", 20.0)])).unwrap_err();
        assert!(
            e.contains("needs a strategy with offset and rebalance_days"),
            "{e}"
        );
        assert!(sleeve_params(&p(&[("sleeves", 2.0), ("offset", 0.0)])).is_err());
    }

    /// Three trending names on 80 weekdays in a fresh bar store under the temp dir.
    fn trending_store(tag: &str) -> (std::path::PathBuf, Paths) {
        let root = std::env::temp_dir().join(format!(
            "web_portfolio_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bars_dir = root.join("bars");
        let store = BarFileStore::new(&bars_dir);
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let days: Vec<i64> = start
            .iter_days()
            .filter(|d| chrono::Datelike::weekday(d).num_days_from_monday() < 5)
            .take(80)
            .map(|d| d.and_hms_opt(5, 0, 0).unwrap().and_utc().timestamp_millis())
            .collect();
        for (sym, g) in [("AAA", 1.01), ("BBB", 1.004), ("CCC", 0.998)] {
            let sym = Symbol::from(sym);
            let series: Vec<Bar> = days
                .iter()
                .enumerate()
                .map(|(i, &ts)| {
                    let c = 100.0 * f64::powi(g, i as i32);
                    Bar {
                        symbol: sym.clone(),
                        ts,
                        open: c,
                        high: c,
                        low: c,
                        close: c,
                        volume: 1_000_000.0,
                    }
                })
                .collect();
            store.append(&sym, Timeframe::Day1, &series).unwrap();
        }
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let paths = Paths {
            backtest: s(&root.join("backtests")),
            portfolio: s(&root.join("runs")),
            events: s(&root.join("events.jsonl")),
            bars: s(&bars_dir),
            reports: s(&root.join("reports")),
            universe: s(&root.join("universe.csv")),
        };
        (root, paths)
    }

    #[tokio::test]
    async fn sleeves_run_staggered_copies_and_echo_the_base_params() {
        let (root, paths) = trending_store("sleeves");
        let post = |strategy: &str, params: Value| {
            post_portfolio_run(
                State(paths.clone()),
                Json(request(json!({
                    "symbols": ["AAA", "BBB", "CCC"],
                    "strategy": strategy,
                    "params": params,
                    "days": 40,
                    "benchmark": null,
                    "persist": false,
                }))),
            )
        };
        let params = json!({
            "blend": 0, "lookback": 20, "skip": 0, "top_n": 2, "hold_rank": 2,
            "rebalance_days": 10, "offset": 3, "trend_sma": 0, "regime_sma": 0,
            "min_dollar_volume_m": 0, "sleeves": 2,
        });
        let Json(run) = post("momentum_guard", params).await.unwrap();
        assert_eq!(run.config.params["offset"], 3.0, "the base offset");
        assert_eq!(run.config.params["sleeves"], 2.0);
        let index: HashMap<i64, usize> = run
            .days
            .iter()
            .enumerate()
            .map(|(i, d)| (d.ts, i))
            .collect();
        // Sleeve 1 decides on days 3, 13, ...; sleeve 2 on days 8, 18, ...
        let mut seen = [false; 2];
        for f in run.days.iter().flat_map(|d| &d.fills) {
            let day = index[&f.decided_ts];
            let (sleeve, want) = if f.reason.starts_with("S1: ") {
                (0, 3)
            } else if f.reason.starts_with("S2: ") {
                (1, 8)
            } else {
                panic!("untagged fill {f:?}");
            };
            assert_eq!(day % 10, want, "{f:?}");
            seen[sleeve] = true;
        }
        assert_eq!(seen, [true, true]);
        assert_eq!(
            run.metrics.fills as usize,
            run.days.iter().map(|d| d.fills.len()).sum::<usize>()
        );

        // A strategy without a sleeves param refuses it as an unknown param.
        let (status, body) = post("momentum_rotation", json!({ "sleeves": 2 }))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body.0["error"]
                .as_str()
                .unwrap()
                .contains("unknown param sleeves"),
            "{body:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
