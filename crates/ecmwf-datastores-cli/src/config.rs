use std::{
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveTime};
use ecmwf_datastores_client::{
    CollectionId, Selection,
    planning::{Planner, PlanningRequest},
};
use serde::Deserialize;
use serde_json::{Map, Number, Value};

mod encoding;
pub use encoding::{Encoding, PackedType, Packing};

/// Local `NetCDF` Zstd level. Zero preserves the default download behavior.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(try_from = "u8")]
pub struct CompressionLevel(u8);

impl CompressionLevel {
    /// Whether to recompress the result.
    pub const fn enabled(self) -> bool {
        self.0 != 0
    }

    /// The validated Zstd level, or zero when disabled.
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for CompressionLevel {
    type Error = &'static str;

    fn try_from(level: u8) -> Result<Self, Self::Error> {
        match level {
            0 => Ok(Self::default()),
            1..=22 if cfg!(feature = "netcdf-assembly") => Ok(Self(level)),
            1..=22 => Err("compression requires the netcdf-assembly feature"),
            _ => Err("compression_level must be in 0..=22"),
        }
    }
}

impl std::str::FromStr for CompressionLevel {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<u8>()
            .map_err(|_| "expected a compression level in 0..=22")?
            .try_into()
    }
}

/// Planning types shared with library consumers.
pub use ecmwf_datastores_client::planning::{
    DEFAULT_MAX_ITEMS, DEFAULT_MAX_REQUESTS, DatasetProfile, GeographicArea as BoundingBox,
    TimeRange,
};

/// Default number of jobs allowed to wait or run on the server concurrently.
pub const DEFAULT_MAX_ACTIVE_JOBS: usize = 2;
/// Default number of result assets downloaded concurrently.
pub const DEFAULT_MAX_CONCURRENT_DOWNLOADS: usize = 1;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    #[serde(default)]
    compression_level: CompressionLevel,
    #[serde(default)]
    packing: Vec<Packing>,

    bbox: Option<RawBoundingBox>,

    time: Option<RawTimeRange>,

    #[serde(default)]
    split: RawSplit,

    output: Option<PathBuf>,

    dataset: String,

    #[serde(default)]
    request: toml::Table,

    #[serde(default)]
    execution: ExecutionConfig,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawSplit {
    max_items: NonZeroUsize,
    max_requests: NonZeroUsize,
}

impl Default for RawSplit {
    fn default() -> Self {
        Self {
            max_items: NonZeroUsize::new(DEFAULT_MAX_ITEMS)
                .expect("default item limit is non-zero"),
            max_requests: NonZeroUsize::new(DEFAULT_MAX_REQUESTS)
                .expect("default request limit is non-zero"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTimeRange {
    end: String,

    start: String,

    #[serde(default)]
    times: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBoundingBox {
    lat: [f64; 2],

    lon: [f64; 2],
}

/// Parsed retrieval configuration with validated structural invariants.
#[derive(Debug, Clone)]
pub struct RetrievalSpec {
    encoding: Encoding,

    output: Option<PathBuf>,

    request: PlanningRequest,

    execution: ExecutionConfig,

    planner: Planner,
}

impl RetrievalSpec {
    /// Local `NetCDF` compression applied after downloading.
    pub const fn compression_level(&self) -> CompressionLevel {
        self.encoding.compression
    }

    /// Local output settings, never sent to the provider.
    pub const fn encoding(&self) -> &Encoding {
        &self.encoding
    }

    /// Take the local output settings once retrieval is complete.
    pub fn into_encoding(self) -> Encoding {
        self.encoding
    }

    /// Returns the structured bounding box, when specified.
    pub const fn bbox(&self) -> Option<BoundingBox> {
        self.request.area()
    }

    /// Returns the structured time range, when specified.
    pub fn time(&self) -> Option<&TimeRange> {
        self.request.time()
    }

    /// Parses a retrieval configuration from TOML text.
    pub fn parse(source: &str) -> Result<Self> {
        let raw: RawSpec = toml::from_str(source).context("invalid TOML")?;
        raw.try_into()
    }

    /// Returns the configured base output path, when specified.
    pub fn output(&self) -> Option<&Path> {
        self.output.as_deref()
    }

    /// Returns the dataset-specific planning profile.
    pub fn profile(&self) -> DatasetProfile {
        self.request.profile()
    }

    /// Returns the target CDS collection.
    pub fn dataset(&self) -> &CollectionId {
        self.request.dataset()
    }

    /// Returns the dataset-specific request parameters.
    pub const fn request(&self) -> &Selection {
        self.request.request()
    }

    /// Reads and parses a retrieval configuration from a TOML file.
    pub fn from_path(path: &Path) -> Result<Self> {
        let source = fs::read_to_string(path)
            .with_context(|| format!("failed to read configuration {}", path.display()))?;
        Self::parse(&source)
            .with_context(|| format!("failed to parse configuration {}", path.display()))
    }

    /// Returns the bounded-concurrency settings used during retrieval.
    pub const fn execution(&self) -> ExecutionConfig {
        self.execution
    }

    /// Returns the maximum estimated number of items in one request.
    pub const fn max_items(&self) -> NonZeroUsize {
        self.planner.max_items()
    }
    /// Returns the maximum number of requests in one plan.
    pub const fn max_requests(&self) -> NonZeroUsize {
        self.planner.max_requests()
    }

    /// Converts CLI configuration into the path-independent library request.
    pub fn planning_request(&self) -> PlanningRequest {
        self.request.clone()
    }

    pub(crate) const fn as_planning_request(&self) -> &PlanningRequest {
        &self.request
    }

    pub(crate) const fn planner(&self) -> Planner {
        self.planner
    }
}

impl TryFrom<RawSpec> for RetrievalSpec {
    type Error = anyhow::Error;

    fn try_from(raw: RawSpec) -> Result<Self> {
        let dataset = CollectionId::try_from(raw.dataset)?;
        let profile = DatasetProfile::for_collection(&dataset);
        if raw.time.is_some() && profile == DatasetProfile::Other {
            bail!(
                "structured time ranges are not supported for dataset `{dataset}`; use exact fields in [request]"
            );
        }
        if raw.bbox.is_some() && profile == DatasetProfile::Other {
            bail!(
                "structured bbox is not supported for dataset `{dataset}`; use exact fields in [request]"
            );
        }
        let bbox = raw
            .bbox
            .map(|bbox| BoundingBox::new(bbox.lat, bbox.lon))
            .transpose()?;
        let time = raw
            .time
            .map(|time| -> Result<TimeRange> {
                let start = parse_date(&time.start, "time.start")?;
                let end = parse_date(&time.end, "time.end")?;
                let times = time
                    .times
                    .into_iter()
                    .map(|value| {
                        NaiveTime::parse_from_str(&value, "%H:%M")
                            .with_context(|| format!("invalid time `{value}`; expected HH:MM"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(TimeRange::new(start, end, times)?)
            })
            .transpose()?;
        if matches!(
            profile,
            DatasetProfile::Era5Hourly | DatasetProfile::Era5LandHourly
        ) && time.as_ref().is_some_and(|time| time.times().is_empty())
        {
            bail!("time.times must contain at least one HH:MM value for hourly ERA5 datasets");
        }
        if profile == DatasetProfile::Era5Daily
            && time.as_ref().is_some_and(|time| !time.times().is_empty())
        {
            bail!("time.times is not supported for daily ERA5 datasets");
        }
        let request = table_to_json(raw.request)?;
        if let Some(path) = empty_array_path(&request) {
            bail!("request{path} must not be an empty array");
        }
        let request = Selection::try_from(request)?;
        let encoding = Encoding::new(raw.compression_level, raw.packing)?;
        if encoding.enabled() {
            let fields = request.as_map();
            if fields
                .get("download_format")
                .is_some_and(|v| v != "unarchived")
                || fields
                    .get("data_format")
                    .or_else(|| fields.get("format"))
                    .is_some_and(|v| matches!(v.as_str(), Some("grib" | "grib2")))
            {
                bail!("local output encoding requires unarchived NetCDF data");
            }
        }
        let mut request = PlanningRequest::new(dataset, request);
        if let Some(time) = time {
            request = request.with_time_range(time);
        }
        if let Some(area) = bbox {
            request = request.with_area(area);
        }
        Ok(Self {
            encoding,
            output: raw.output,
            request,
            planner: Planner::new()
                .with_max_items(raw.split.max_items)
                .with_max_requests(raw.split.max_requests),
            execution: raw.execution,
        })
    }
}

/// Bounded-concurrency settings for the retrieval pipeline.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionConfig {
    max_active_jobs: NonZeroUsize,
    max_concurrent_downloads: NonZeroUsize,
}

impl ExecutionConfig {
    /// Returns the maximum number of jobs waiting or running on the server.
    pub const fn max_active_jobs(self) -> NonZeroUsize {
        self.max_active_jobs
    }
    /// Returns the maximum number of simultaneous asset downloads.
    pub const fn max_concurrent_downloads(self) -> NonZeroUsize {
        self.max_concurrent_downloads
    }
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            max_active_jobs: NonZeroUsize::new(DEFAULT_MAX_ACTIVE_JOBS)
                .expect("default active job limit is non-zero"),
            max_concurrent_downloads: NonZeroUsize::new(DEFAULT_MAX_CONCURRENT_DOWNLOADS)
                .expect("default concurrent download limit is non-zero"),
        }
    }
}

fn parse_date(value: &str, field: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .with_context(|| format!("invalid {field} `{value}`; expected YYYY-MM-DD"))
}

fn toml_to_json(value: toml::Value) -> Result<Value> {
    Ok(match value {
        toml::Value::String(value) => Value::String(value),
        toml::Value::Integer(value) => Value::Number(value.into()),
        toml::Value::Float(value) => Value::Number(
            Number::from_f64(value)
                .context("request contains a non-finite floating-point value")?,
        ),
        toml::Value::Boolean(value) => Value::Bool(value),
        toml::Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(toml_to_json)
                .collect::<Result<_>>()?,
        ),
        toml::Value::Table(table) => table_to_json(table)?,
        toml::Value::Datetime(value) => {
            bail!("TOML date/time `{value}` in [request] must be quoted")
        }
    })
}

fn table_to_json(table: toml::Table) -> Result<Value> {
    let values = table
        .into_iter()
        .map(|(key, value)| Ok((key, toml_to_json(value)?)))
        .collect::<Result<Map<_, _>>>()?;
    Ok(Value::Object(values))
}

fn empty_array_path(value: &Value) -> Option<String> {
    match value {
        Value::Array(values) if values.is_empty() => Some(String::new()),
        Value::Array(values) => values.iter().enumerate().find_map(|(index, value)| {
            empty_array_path(value).map(|path| format!("[{index}]{path}"))
        }),
        Value::Object(values) => values
            .iter()
            .find_map(|(key, value)| empty_array_path(value).map(|path| format!(".{key}{path}"))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_era5_request() {
        let spec = RetrievalSpec::parse(
            r#"
dataset = "reanalysis-era5-pressure-levels"
output = "temperature.nc"

[bbox]
lat = [50.0, 60.0]
lon = [20.0, 40.0]

[time]
start = "2024-01-01"
end = "2024-01-31"
times = ["00:00", "12:00"]

[request]
variable = ["temperature"]
pressure_level = ["500", "1000"]
data_format = "netcdf"
"#,
        )
        .unwrap();

        assert_eq!(spec.profile(), DatasetProfile::Era5Hourly);
        for (actual, expected) in spec
            .bbox()
            .unwrap()
            .cds_order()
            .into_iter()
            .zip([60.0, 20.0, 50.0, 40.0])
        {
            approx::assert_abs_diff_eq!(actual, expected);
        }
        assert_eq!(
            spec.time().unwrap().times(),
            [
                NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                NaiveTime::from_hms_opt(12, 0, 0).unwrap()
            ]
        );
    }

    #[test]
    fn rejects_structured_time_for_unknown_dataset() {
        let error = RetrievalSpec::parse(
            r#"
dataset = "some-future-dataset"
[time]
start = "2024-01-01"
end = "2024-01-02"
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("structured time ranges"));
    }

    #[test]
    fn parses_daily_era5_range_without_times() {
        let spec = RetrievalSpec::parse(
            r#"
dataset = "derived-era5-single-levels-daily-statistics"
[time]
start = "2021-01-01"
end = "2026-09-30"
[request]
variable = ["2m_temperature"]
"#,
        )
        .unwrap();

        assert_eq!(spec.profile(), DatasetProfile::Era5Daily);
        assert_eq!(spec.time().unwrap().times(), []);
    }

    #[test]
    fn rejects_times_for_daily_era5_range() {
        let error = RetrievalSpec::parse(
            r#"
dataset = "derived-era5-single-levels-daily-statistics"
[time]
start = "2025-01-01"
end = "2025-01-31"
times = ["00:00"]
"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("not supported for daily ERA5"));
    }

    #[test]
    fn rejects_empty_request_axes() {
        for (request, path) in [
            ("variable = []", "request.variable"),
            ("coordinates = [[1, 2], []]", "request.coordinates[1]"),
            ("custom = { nested = [] }", "request.custom.nested"),
        ] {
            let source = format!("dataset = 'reanalysis-era5-land'\n[request]\n{request}\n");
            let error = RetrievalSpec::parse(&source).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{path} must not be an empty array")
            );
        }
    }

    #[test]
    fn uses_default_execution_limits_and_accepts_overrides() {
        for (execution, expected) in [
            (
                "",
                [DEFAULT_MAX_ACTIVE_JOBS, DEFAULT_MAX_CONCURRENT_DOWNLOADS],
            ),
            (
                "[execution]",
                [DEFAULT_MAX_ACTIVE_JOBS, DEFAULT_MAX_CONCURRENT_DOWNLOADS],
            ),
            (
                "[execution]\nmax_active_jobs = 4",
                [4, DEFAULT_MAX_CONCURRENT_DOWNLOADS],
            ),
            (
                "[execution]\nmax_concurrent_downloads = 3",
                [DEFAULT_MAX_ACTIVE_JOBS, 3],
            ),
            (
                "[execution]\nmax_active_jobs = 4\nmax_concurrent_downloads = 3",
                [4, 3],
            ),
        ] {
            let source = format!("dataset = 'future-dataset'\n{execution}\n");
            let spec = RetrievalSpec::parse(&source).unwrap();
            assert_eq!(
                [
                    spec.execution().max_active_jobs().get(),
                    spec.execution().max_concurrent_downloads().get(),
                ],
                expected
            );
        }
    }

    #[test]
    fn uses_default_split_limits_and_accepts_overrides() {
        for (split, expected) in [
            ("", [DEFAULT_MAX_ITEMS, DEFAULT_MAX_REQUESTS]),
            ("[split]", [DEFAULT_MAX_ITEMS, DEFAULT_MAX_REQUESTS]),
            ("[split]\nmax_items = 7", [7, DEFAULT_MAX_REQUESTS]),
            ("[split]\nmax_requests = 3", [DEFAULT_MAX_ITEMS, 3]),
            ("[split]\nmax_items = 7\nmax_requests = 3", [7, 3]),
        ] {
            let source = format!("dataset = 'future-dataset'\n{split}\n");
            let spec = RetrievalSpec::parse(&source).unwrap();
            assert_eq!(
                [spec.max_items().get(), spec.max_requests().get()],
                expected
            );
        }
    }

    #[test]
    fn rejects_zero_and_unknown_limits() {
        for (section, fields) in [
            ("execution", ["max_active_jobs", "max_concurrent_downloads"]),
            ("split", ["max_items", "max_requests"]),
        ] {
            for field in fields {
                let source = format!("dataset = 'future-dataset'\n[{section}]\n{field} = 0\n");
                assert!(
                    RetrievalSpec::parse(&source).is_err(),
                    "accepted {field} = 0"
                );
            }
            let source = format!("dataset = 'future-dataset'\n[{section}]\nunknown_limit = 1\n");
            assert!(
                RetrievalSpec::parse(&source).is_err(),
                "accepted unknown {section} field"
            );
        }
    }
}
