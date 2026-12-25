//! Local usage measurement and aggregation engine.
//!
//! `agent-statistics` owns the generic machinery behind a host's local token
//! usage reporting: the usage journal, the incremental projection, windowing,
//! attribution, retained-report persistence, the usage-source host composition,
//! model-identity projection and private request counters. [`resource`] samples
//! selected processes without writing their stores; [`probe`] is the
//! unidirectional read-only snapshot surface upstream components pull through.
//! Product knowledge — which agents carry usage capability and how one agent's
//! history reads — arrives through the installed [`host::StatisticsHost`] port;
//! per-agent readers that need no product infrastructure live in A4AA and are
//! consumed from there.

pub mod attribution;
mod command;
pub mod model_identity;
mod params;
pub mod registry;

pub mod contract;
pub mod dimensions;
pub mod export;
pub mod gateway;
pub mod host;
pub mod incremental;
pub mod journal;
pub mod metrics_endpoint;
pub mod normalize;
pub mod persistence;
pub mod probe;
pub mod resource;
pub mod source_host;
pub mod trace;
pub mod transcript;
pub mod usage_ledger;
pub mod variant;
pub mod window;

pub use command::{report, scan};
pub use host::{StatisticsHost, install_host};
pub use registry::{EmptyModelRegistry, ModelRegistry, ResolvedModel};
pub use trace::{
    TraceAttributionRecord, TraceAttributionStore, TraceAttributionSummary, TraceBinding,
    trace_attribution_summary,
};
