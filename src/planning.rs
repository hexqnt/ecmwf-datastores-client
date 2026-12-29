//! Provider-aware request planning layered over the low-level client API.

use std::num::TryFromIntError;

use chrono::{Datelike, NaiveDate};
use serde_json::{Map, Value};

use crate::RequestCost;

pub use model::{
    CostingOutcome, DEFAULT_MAX_ITEMS, DEFAULT_MAX_REQUESTS, GeographicArea, Plan, PlannedRequest,
    Planner, PlanningError, PlanningOutcome, PlanningRequest, PlanningResult, TimeRange,
};
pub use profile::DatasetProfile;

type RequestMap = Map<String, Value>;
type CostedMap = (RequestMap, Option<RequestCost>);
type Result<T> = PlanningResult<T>;

macro_rules! invalid {
    ($($argument:tt)*) => {
        return Err(PlanningError::InvalidRequest(format!($($argument)*)))
    };
}

mod calendar;
mod costing;
mod engine;
mod mars;
mod model;
mod profile;

trait PlanningContext<T> {
    fn or_invalid(self, message: &'static str) -> Result<T>;
}

impl<T> PlanningContext<T> for Option<T> {
    fn or_invalid(self, message: &'static str) -> Result<T> {
        self.ok_or_else(|| PlanningError::InvalidRequest(message.into()))
    }
}

impl<T, E> PlanningContext<T> for std::result::Result<T, E> {
    fn or_invalid(self, message: &'static str) -> Result<T> {
        self.map_err(|_| PlanningError::InvalidRequest(message.into()))
    }
}

impl From<TryFromIntError> for PlanningError {
    fn from(_: TryFromIntError) -> Self {
        Self::InvalidRequest("numeric value is outside the supported range".into())
    }
}

fn is_non_item_key(key: &str) -> bool {
    matches!(
        key,
        "area" | "grid" | "data_format" | "download_format" | "format" | "target"
    )
}

fn balanced_ranges(
    item_count: usize,
    suggested_parts: usize,
) -> impl ExactSizeIterator<Item = std::ops::Range<usize>> {
    let part_count = suggested_parts.clamp(2, item_count);
    let mut start = 0;
    let mut remaining = item_count;
    (0..part_count).map(move |index| {
        let part_len = remaining.div_ceil(part_count - index);
        let range = start..start + part_len;
        start += part_len;
        remaining -= part_len;
        range
    })
}

fn ensure_absent(request: &RequestMap, keys: &[&str]) -> Result<()> {
    if let Some(key) = keys.iter().find(|key| request.contains_key(**key)) {
        invalid!("`{key}` cannot be present in [request] when its structured section is used");
    }
    Ok(())
}

fn ensure_months_bounded(start: NaiveDate, end: NaiveDate, max_requests: usize) -> Result<()> {
    let months = i64::from(end.year() - start.year()) * 12 + i64::from(end.month())
        - i64::from(start.month())
        + 1;
    if u64::try_from(months)? > u64::try_from(max_requests)? {
        invalid!("plan exceeds the configured limit of {max_requests} requests");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
