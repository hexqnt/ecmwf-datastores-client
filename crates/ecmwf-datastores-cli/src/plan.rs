use std::path::{Path, PathBuf};

use anyhow::Result;
use ecmwf_datastores_client::{
    Client, CollectionId, RequestCost, Selection,
    planning::{self, CostingOutcome},
};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::RetrievalSpec;

/// Serializable description of one planned request.
#[derive(Debug, Serialize)]
pub struct PlanEntry<'a> {
    /// One-based request number.
    pub number: usize,

    /// Assigned output file.
    pub output: &'a Path,

    /// Exact selection sent to CDS.
    pub request: &'a Selection,

    /// Server-side cost estimate, when online planning succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cost: Option<&'a RequestCost>,

    /// Estimated Cartesian item count.
    pub estimated_items: Option<usize>,
}

/// Serializable description of a complete retrieval plan.
#[derive(Debug, Serialize)]
pub struct PlanSummary<'a> {
    /// Final user-visible file produced after all requests complete.
    pub output: PathBuf,

    /// CDS collection identifier.
    pub dataset: &'a CollectionId,

    /// Requests in submission order.
    pub requests: Vec<PlanEntry<'a>>,

    /// Sum of estimated item counts, or unknown if any request cannot be estimated.
    pub estimated_items: Option<usize>,
}

impl<'a> PlanSummary<'a> {
    /// Creates a borrowed serializable summary.
    pub fn new(spec: &'a RetrievalSpec, requests: &'a [PlannedRequest]) -> Self {
        Self {
            dataset: spec.dataset(),
            output: final_output(spec, requests),
            requests: requests
                .iter()
                .enumerate()
                .map(|(index, request)| PlanEntry {
                    number: index + 1,
                    estimated_items: request.estimated_items(),
                    provider_cost: request.provider_cost(),
                    output: &request.output,
                    request: request.selection(),
                })
                .collect(),
            estimated_items: requests.iter().try_fold(0_usize, |total, request| {
                total.checked_add(request.estimated_items()?)
            }),
        }
    }
}

/// One bounded CDS request and its deterministic output path.
#[derive(Debug, Clone)]
pub struct PlannedRequest {
    output: PathBuf,

    request: planning::PlannedRequest,
}

impl PlannedRequest {
    /// Returns the file target assigned to this request.
    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Returns the exact selection sent to CDS.
    pub const fn selection(&self) -> &Selection {
        self.request.selection()
    }

    /// Returns the server-side cost estimate used to build the plan, when available.
    pub const fn provider_cost(&self) -> Option<&RequestCost> {
        self.request.provider_cost()
    }

    /// Returns the estimated Cartesian item count.
    pub const fn estimated_items(&self) -> Option<usize> {
        self.request.estimated_items()
    }
}

fn part_path(base: &Path, index: usize, total: usize) -> PathBuf {
    let mut filename = std::ffi::OsString::from(".");
    filename.push(
        base.file_stem()
            .unwrap_or_else(|| std::ffi::OsStr::new("download")),
    );
    filename.push(format!(".part-{:04}-of-{total:04}", index + 1));
    if let Some(extension) = base.extension() {
        filename.push(".");
        filename.push(extension);
    }
    base.with_file_name(filename)
}

/// Expands and partitions a validated retrieval specification locally.
pub fn build_plan(spec: &RetrievalSpec) -> Result<Vec<PlannedRequest>> {
    let plan = spec.planner().plan_locally(spec.as_planning_request())?;
    Ok(finish_plan(spec, plan.into_requests()))
}

fn finish_plan(
    spec: &RetrievalSpec,
    requests: Vec<planning::PlannedRequest>,
) -> Vec<PlannedRequest> {
    let base_output = requested_output(
        spec,
        requests.first().map(|request| request.selection().as_map()),
    );
    let total = requests.len();
    requests
        .into_iter()
        .enumerate()
        .map(|(index, request)| PlannedRequest {
            request,
            output: if total == 1 && !spec.encoding().enabled() {
                base_output.clone()
            } else {
                part_path(&base_output, index, total)
            },
        })
        .collect()
}

/// Returns the single user-visible output represented by a plan.
pub fn final_output(spec: &RetrievalSpec, requests: &[PlannedRequest]) -> PathBuf {
    requested_output(
        spec,
        requests.first().map(|request| request.selection().as_map()),
    )
}

fn default_output(spec: &RetrievalSpec, request: Option<&Map<String, Value>>) -> PathBuf {
    PathBuf::from(format!("{}.{}", spec.dataset(), output_extension(request)))
}

fn output_extension(request: Option<&Map<String, Value>>) -> &str {
    let Some(request) = request else { return "bin" };
    if request
        .get("download_format")
        .and_then(Value::as_str)
        .is_some_and(|format| format != "unarchived")
    {
        return "zip";
    }
    match request
        .get("data_format")
        .or_else(|| request.get("format"))
        .and_then(Value::as_str)
    {
        Some("netcdf" | "netcdf_legacy") => "nc",
        Some(format)
            if !format.is_empty()
                && format
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
        {
            format
        }
        _ => "bin",
    }
}

fn requested_output(spec: &RetrievalSpec, request: Option<&Map<String, Value>>) -> PathBuf {
    spec.output()
        .map_or_else(|| default_output(spec, request), Path::to_path_buf)
}

/// Builds a plan using provider costs with an automatic local fallback.
pub async fn build_adaptive_plan(
    spec: &RetrievalSpec,
    client: &Client,
) -> Result<(Vec<PlannedRequest>, CostingOutcome)> {
    let outcome = spec
        .planner()
        .plan(client, spec.as_planning_request())
        .await?;
    let (plan, costing) = outcome.into_parts();
    Ok((finish_plan(spec, plan.into_requests()), costing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_output_stems_and_extensions() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let base = Path::new(OsStr::from_bytes(b"output/result-\xff.nc-\xfe"));
        let expected = Path::new(OsStr::from_bytes(
            b"output/.result-\xff.part-0001-of-0002.nc-\xfe",
        ));
        assert_eq!(part_path(base, 0, 2), expected);
    }

    #[test]
    fn assigns_deterministic_paths_to_split_plan() {
        let spec = RetrievalSpec::parse(
            r#"
dataset = "reanalysis-era5-pressure-levels"
output = "result.nc"
[time]
start = "2024-01-30"
end = "2024-02-02"
times = ["00:00", "12:00"]
[split]
max_items = 4
[request]
variable = ["temperature"]
pressure_level = ["500"]
"#,
        )
        .unwrap();

        let plan = build_plan(&spec).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].output(), Path::new(".result.part-0001-of-0002.nc"));
        assert_eq!(plan[1].output(), Path::new(".result.part-0002-of-0002.nc"));
    }

    #[test]
    fn assigns_safe_default_output_extensions() {
        for (request, extension) in [
            ("data_format = '../../outside'", "bin"),
            ("data_format = 'netcdf'", "nc"),
            ("format = 'grib'", "grib"),
            ("data_format = 'netcdf_legacy'", "nc"),
            ("data_format = ['netcdf']\nformat = 'grib'", "bin"),
            ("download_format = ''\ndata_format = 'netcdf'", "zip"),
            (
                "download_format = 'unarchived'\ndata_format = 'netcdf'",
                "nc",
            ),
        ] {
            let source = format!("dataset = 'future-dataset'\n[request]\n{request}\n");
            let spec = RetrievalSpec::parse(&source).unwrap();
            let plan = build_plan(&spec).unwrap();
            assert_eq!(
                plan[0].output(),
                Path::new(&format!("future-dataset.{extension}"))
            );
        }
    }

    #[test]
    fn preserves_unknown_raw_requests() {
        let spec = RetrievalSpec::parse(
            r#"
dataset = "future-dataset"
[request]
coordinates = [[1, 2], [3, 4]]
"#,
        )
        .unwrap();
        let plan = build_plan(&spec).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].estimated_items(), None);
        assert_eq!(
            plan[0].selection().as_map()["coordinates"],
            json!([[1, 2], [3, 4]])
        );
    }

    #[cfg(feature = "netcdf-assembly")]
    #[test]
    fn compression_stages_one_download_without_changing_provider_selection() {
        let config = "dataset='example'\noutput='out.nc'\n[request]\ndata_format='netcdf'";
        let spec = RetrievalSpec::parse(&format!("compression_level=19\n{config}")).unwrap();
        let plan = build_plan(&spec).unwrap();
        assert_eq!(spec.compression_level().get(), 19);
        assert_eq!(plan[0].output(), Path::new(".out.part-0001-of-0001.nc"));
        assert_eq!(final_output(&spec, &plan), Path::new("out.nc"));
        assert!(
            !plan[0]
                .selection()
                .as_map()
                .contains_key("compression_level")
        );
        let disabled = RetrievalSpec::parse(&format!("compression_level=0\n{config}")).unwrap();
        assert_eq!(
            build_plan(&disabled).unwrap()[0].output(),
            Path::new("out.nc")
        );
        assert!(RetrievalSpec::parse(&format!("compression_level=23\n{config}")).is_err());
    }
}
