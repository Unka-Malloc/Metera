pub const PROTOCOL: &str = "metera.kernel.v2";
pub mod attribution;
pub mod dimensions;
pub mod store;
pub mod window;
pub use acop_usage_core::{ReadPlan, SchemaCapture, SqliteUsageSpec, UsageSession};
pub use window::{WindowDate, WindowProjection};
#[cfg(feature = "host")]
mod host;
#[cfg(feature = "host")]
mod store_host;
#[cfg(feature = "host")]
pub use host::{Error, Kernel};
#[cfg(all(feature = "host", test))]
mod store_host_tests;
