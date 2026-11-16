use crate::attribution::{
    MAX_TRACE_ATTRIBUTION_RECORDS, TraceAttributionRecord, TraceAttributionSummary,
};
use crate::dimensions::{DimensionAggregation, DimensionAggregationRequest, MAX_DIMENSION_SAMPLES};
use crate::store::{AdvanceInput, SessionUsage, UsageAdvance};
use crate::window::{MAX_WINDOW_DATES, WindowProjection};
use crate::{Error, Kernel, ReadPlan, SchemaCapture, SqliteUsageSpec, UsageSession};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::Envelope)
}

fn field<T: DeserializeOwned>(mut value: Value, key: &str) -> Result<T, Error> {
    let value = value
        .as_object_mut()
        .and_then(|value| value.remove(key))
        .ok_or(Error::Envelope)?;
    decode(value)
}

impl Kernel {
    pub fn bundled() -> Result<Self, Error> {
        Self::new(include_bytes!("../wasm/metera.wasm"))
    }

    pub fn store_schema(&mut self, spec: &SqliteUsageSpec) -> Result<ReadPlan, Error> {
        decode(self.call("store.schema", json!({"spec": spec}))?)
    }

    pub fn store_plan(
        &mut self,
        spec: &SqliteUsageSpec,
        schema: &SchemaCapture,
    ) -> Result<ReadPlan, Error> {
        decode(self.call("store.plan", json!({"spec": spec, "schema": schema}))?)
    }

    pub fn store_decode(
        &mut self,
        spec: &SqliteUsageSpec,
        records: &[Value],
    ) -> Result<Vec<UsageSession>, Error> {
        field(
            self.call("store.decode", json!({"spec": spec, "records": records}))?,
            "sessions",
        )
    }

    pub fn store_normalize(
        &mut self,
        spec: &SqliteUsageSpec,
        records: &[Value],
    ) -> Result<Vec<SessionUsage>, Error> {
        field(
            self.call("store.normalize", json!({"spec": spec, "records": records}))?,
            "sessions",
        )
    }

    pub fn store_advance(&mut self, series: &[AdvanceInput]) -> Result<Vec<UsageAdvance>, Error> {
        field(
            self.call("store.advance", json!({"series": series}))?,
            "advances",
        )
    }

    /// Ask the kernel to decide the local calendar day of each timestamp and
    /// whether it lies inside the requested window. `params` must name the
    /// observation instant (`now`): the kernel refuses a projection that would
    /// otherwise depend on the host's wall clock.
    pub fn project_window(
        &mut self,
        params: &Value,
        dates: &[String],
    ) -> Result<WindowProjection, Error> {
        if dates.len() > MAX_WINDOW_DATES {
            return Err(Error::TooLarge);
        }
        decode(self.call("window.project", json!({"params": params, "dates": dates}))?)
    }

    /// Fold trace/turn attribution reports through the shared kernel rule.
    /// Reports are deduplicated by their host-issued measurement reference;
    /// the kernel's answer is the same strongly typed summary a Rust host
    /// computes natively.
    pub fn aggregate_attribution(
        &mut self,
        reports: &[TraceAttributionRecord],
    ) -> Result<TraceAttributionSummary, Error> {
        if reports.len() > MAX_TRACE_ATTRIBUTION_RECORDS {
            return Err(Error::TooLarge);
        }
        decode(self.call("attribution.aggregate", json!({"records": reports}))?)
    }

    /// Fold open-label samples through the kernel's `dimensions.aggregate`
    /// operation. The label vocabulary is the caller's.
    pub fn aggregate_dimensions(
        &mut self,
        request: &DimensionAggregationRequest,
    ) -> Result<DimensionAggregation, Error> {
        if request.samples.len() > MAX_DIMENSION_SAMPLES {
            return Err(Error::TooLarge);
        }
        decode(self.call(
            "dimensions.aggregate",
            serde_json::to_value(request).map_err(|_| Error::Envelope)?,
        )?)
    }
}
