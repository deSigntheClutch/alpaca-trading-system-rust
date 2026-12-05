//! `PortfolioStore` — one file per portfolio run as `data/portfolio/<run_id>.json`
//! (#117), mirroring `BacktestStore`: never overwritten, listed newest first, served
//! by id. The file is the whole `PortfolioResult`, so a run can be re-read and
//! compared later without re-running it.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::domain::portfolio::{PortfolioResult, PortfolioRunConfig, PortfolioRunSummary};

use super::report_store::{atomic_write, read_opt};

/// Default directory, overridable with `PORTFOLIO_STORE`.
pub const DEFAULT_DIR: &str = "data/portfolio";

pub struct PortfolioStore {
    dir: PathBuf,
}

/// Just enough of a run file for the list. serde skips the per-day series without
/// building it, so listing stays cheap even when each file is megabytes.
#[derive(Deserialize)]
struct Head {
    run_id: String,
    created_at: i64,
    config: PortfolioRunConfig,
    metrics: HeadMetrics,
}

#[derive(Deserialize)]
struct HeadMetrics {
    total_return: f64,
    max_drawdown: f64,
}

impl PortfolioStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, run_id: &str) -> PathBuf {
        self.dir.join(format!("{run_id}.json"))
    }

    pub fn write(&self, result: &PortfolioResult) -> std::io::Result<PathBuf> {
        if !is_safe_id(&result.run_id) {
            return Err(std::io::Error::other(format!(
                "bad run id '{}'",
                result.run_id
            )));
        }
        fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_vec(result).map_err(std::io::Error::other)?;
        let path = self.path(&result.run_id);
        atomic_write(&path, &json)?;
        Ok(path)
    }

    pub fn read(&self, run_id: &str) -> std::io::Result<Option<PortfolioResult>> {
        if !is_safe_id(run_id) {
            return Ok(None);
        }
        read_opt(&self.path(run_id))
    }

    /// Every run on disk, newest first. A file that does not parse is skipped with a
    /// warning, not fatal.
    pub fn list(&self) -> std::io::Result<Vec<PortfolioRunSummary>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut runs = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match read_opt::<Head>(&path) {
                Ok(Some(h)) => runs.push(PortfolioRunSummary {
                    run_id: h.run_id,
                    created_at: h.created_at,
                    config: h.config,
                    total_return: h.metrics.total_return,
                    max_drawdown: h.metrics.max_drawdown,
                }),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "skipping portfolio run file")
                }
            }
        }
        runs.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        Ok(runs)
    }
}

/// A run id is a file stem we chose; refuse anything that could leave the dir.
fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && !id.contains(['/', '\\', '.'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::portfolio::PortfolioMetrics;
    use std::collections::HashMap;

    fn result(run_id: &str, created_at: i64, total_return: f64) -> PortfolioResult {
        PortfolioResult {
            run_id: run_id.into(),
            created_at,
            config: PortfolioRunConfig {
                strategy: "equal_weight".into(),
                params: HashMap::from([("gross".to_string(), 1.0)]),
                symbols: vec!["A".into(), "B".into()],
                skipped_symbols: vec![],
                starting_cash: 100_000.0,
                fee_bps: 5.0,
                slippage_bps: 5.0,
                max_gross: 1.0,
                allow_short: false,
                min_trade_pct: 0.005,
                benchmark: Some("SPY".into()),
                monthly_target: 0.1,
                max_trades_per_week: None,
                window_start: "2025-01-02".into(),
                window_end: "2025-12-31".into(),
                git_sha: "abc".into(),
            },
            days: vec![],
            trades: vec![],
            metrics: PortfolioMetrics {
                total_return,
                cagr: 0.0,
                max_drawdown: 0.1,
                sharpe: 0.0,
                num_trades: 0,
                win_rate: 0.0,
                profit_factor: None,
                total_fees: 0.0,
                turnover: 0.0,
                avg_gross_exposure: 0.0,
                benchmark_return: None,
                monthly: vec![],
                best_month: 0.0,
                worst_month: 0.0,
                months_hitting_target: 0,
                max_trades_in_week: 0,
                fills: 0,
            },
        }
    }

    #[test]
    fn write_list_read_round_trip_newest_first() {
        let dir = std::env::temp_dir().join(format!("pf-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = PortfolioStore::new(&dir);
        assert!(
            store.list().unwrap().is_empty(),
            "missing dir lists as empty"
        );

        store.write(&result("run_a", 1, 0.05)).unwrap();
        store.write(&result("run_b", 2, -0.02)).unwrap();
        fs::write(dir.join("junk.json"), b"not json").unwrap();

        let runs = store.list().unwrap();
        assert_eq!(
            runs.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            ["run_b", "run_a"]
        );
        assert_eq!(runs[0].total_return, -0.02);
        assert_eq!(runs[0].max_drawdown, 0.1);
        assert_eq!(
            store.read("run_a").unwrap().unwrap(),
            result("run_a", 1, 0.05)
        );
        assert!(store.read("missing").unwrap().is_none());
        assert!(store.read("../etc/passwd").unwrap().is_none());
        assert!(store.write(&result("../x", 3, 0.0)).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_file_from_before_the_weekly_cap_still_loads() {
        // #119 added config.max_trades_per_week and metrics.max_trades_in_week; a file
        // written before has neither key.
        let dir = std::env::temp_dir().join(format!("pf-store-old-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut v = serde_json::to_value(result("run_old", 1, 0.03)).unwrap();
        v["config"]
            .as_object_mut()
            .unwrap()
            .remove("max_trades_per_week")
            .unwrap();
        v["metrics"]
            .as_object_mut()
            .unwrap()
            .remove("max_trades_in_week")
            .unwrap();
        fs::write(dir.join("run_old.json"), serde_json::to_vec(&v).unwrap()).unwrap();

        let store = PortfolioStore::new(&dir);
        let old = store.read("run_old").unwrap().unwrap();
        assert_eq!(old.config.max_trades_per_week, None);
        assert_eq!(old.metrics.max_trades_in_week, 0);
        assert_eq!(old, result("run_old", 1, 0.03));
        assert_eq!(store.list().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
