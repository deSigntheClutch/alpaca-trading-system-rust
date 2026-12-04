//! Infra: concrete implementations of the ports (`crate::traits`). The only layer
//! that touches the network or a database. Swap an impl without touching engine.
//!
//! Two layers:
//!   - `clients/` — one file per vendor API: auth, base URLs, the HTTP client and the
//!     vendor's wire types. Nothing domain-shaped. `AlpacaClient`, `AnthropicClient`,
//!     `BedrockClient`.
//!   - one file per port, named like its trait, holding every adapter for that port.
//!     An adapter borrows a client (`Arc`) and translates wire types into domain types:
//!     `market.rs` — `BarSource` / `MarketStream`: `AlpacaBars`, `LocalBars`, `FileBars`, `CryptoWs`
//!     `broker.rs` — `Broker`: `AlpacaBroker`
//!     `store.rs`  — `Store`: `ScyllaStore`, `MemStore`
//!     `llm.rs`    — `LlmClient`: `Claude`, `Bedrock`
//!     `news.rs`   — `NewsSource`: `AlpacaNews`
//!   - `portfolio_store.rs` — `PortfolioStore`, one `PortfolioResult` JSON per run (#117).
//!   - `report_store.rs` — `ReportStore`, one `MorningReport` JSON per day plus `latest.json`.
//!   - `bar_store.rs` — `BarFileStore`, the JSONL files under `data/bars/` that the
//!     backfill writes and `LocalBars` (#47) will read. Not a port impl; the storage
//!     primitive both of those share.
//!
//! New port → a new file here (e.g. `fundamentals.rs` for `EarningsCalendar`).
//! New vendor → a new file under `clients/`.

pub mod backtest_store;
pub mod bar_store;
pub mod broker;
pub mod clients;
pub mod llm;
pub mod market;
pub mod news;
pub mod portfolio_store;
pub mod report_store;
pub mod store;

pub use backtest_store::{BacktestStore, RunRecord};
pub use bar_store::{Appended, BarFileStore, Meta};
pub use broker::AlpacaBroker;
pub use clients::{AlpacaClient, AnthropicClient, BedrockClient, FinnhubClient};
pub use llm::{Bedrock, Claude, NoLlm, BEDROCK_SONNET, SONNET};
pub use market::{AlpacaBars, CryptoWs, FileBars, LocalBars};
pub use news::AlpacaNews;
pub use portfolio_store::PortfolioStore;
pub use report_store::ReportStore;
pub use store::{MemStore, ScyllaStore};
