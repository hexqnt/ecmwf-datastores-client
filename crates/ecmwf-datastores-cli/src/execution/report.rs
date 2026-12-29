use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use colored::Colorize as _;
use ecmwf_datastores_cli::{
    config::RetrievalSpec,
    plan::{PlannedRequest, final_output},
};
use ecmwf_datastores_client::{CollectionId, JobId, RequestCost};
use serde::Serialize;

use crate::write_atomic_async;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailurePhase {
    Assembly,

    Downloading,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RetrievalState {
    Failed {
        phase: FailurePhase,

        error: String,

        retained_parts: Vec<PathBuf>,
    },

    Completed {
        final_output: PathBuf,
    },

    Assembling,

    Downloading,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum RequestProgress {
    Planned,

    Submitted {
        #[serde(flatten)]
        submission: SubmissionProgress,
    },

    Processed {
        #[serde(flatten)]
        processing: ProcessingProgress,
    },

    Completed {
        #[serde(flatten)]
        completion: CompletionProgress,
    },

    #[serde(rename = "error")]
    DownloadFailed {
        error: String,

        #[serde(flatten)]
        processing: ProcessingProgress,

        download_ms: u64,
    },

    #[serde(rename = "error")]
    ProcessingFailed {
        error: String,

        #[serde(flatten)]
        submission: SubmissionProgress,

        processing_ms: u64,
    },

    #[serde(rename = "error")]
    SubmissionFailed {
        error: String,

        submitted_ms: u64,
    },
    SubmissionUnknown {
        error: String,

        submitted_ms: u64,
    },
}

impl RequestProgress {
    pub(super) fn submitted(self, job_id: JobId, submitted_ms: u64) -> Self {
        let Self::Planned = self else {
            unreachable!("only a planned request can be submitted");
        };
        Self::Submitted {
            submission: SubmissionProgress {
                job_id,
                submitted_ms,
            },
        }
    }

    pub(super) fn processed(self, processing_ms: u64, bytes: Option<u64>) -> Self {
        let Self::Submitted { submission } = self else {
            unreachable!("only a submitted request can be processed");
        };
        Self::Processed {
            processing: ProcessingProgress {
                bytes,
                submission,
                processing_ms,
            },
        }
    }

    pub(super) fn completed(
        self,
        download_ms: u64,
        bytes: Option<u64>,
        bytes_per_second: Option<u64>,
    ) -> Self {
        let Self::Processed { mut processing } = self else {
            unreachable!("only a processed request can be completed");
        };
        processing.bytes = bytes;
        Self::Completed {
            completion: CompletionProgress {
                processing,
                download_ms,
                bytes_per_second,
            },
        }
    }

    pub(super) fn download_failed(self, download_ms: u64, error: String) -> Self {
        let Self::Processed { processing } = self else {
            unreachable!("only a processed request can fail during download");
        };
        Self::DownloadFailed {
            processing,
            download_ms,
            error,
        }
    }

    pub(super) fn processing_failed(self, processing_ms: u64, error: String) -> Self {
        let Self::Submitted { submission } = self else {
            unreachable!("only a submitted request can fail during processing");
        };
        Self::ProcessingFailed {
            submission,
            processing_ms,
            error,
        }
    }

    pub(super) fn submission_failed(self, submitted_ms: u64, error: String) -> Self {
        let Self::Planned = self else {
            unreachable!("only a planned request can fail during submission");
        };
        Self::SubmissionFailed {
            submitted_ms,
            error,
        }
    }
    pub(super) fn submission_unknown(self, submitted_ms: u64, error: String) -> Self {
        let Self::Planned = self else {
            unreachable!("only a planned request can have an unknown submission outcome");
        };
        Self::SubmissionUnknown {
            submitted_ms,
            error,
        }
    }
}

#[derive(Serialize)]
struct ReportEvent<'a> {
    number: usize,

    #[serde(flatten)]
    progress: &'a RequestProgress,
}

#[derive(Debug, Serialize)]
pub(super) struct RequestReport {
    number: usize,

    pub(super) output: PathBuf,

    request: ecmwf_datastores_client::Selection,

    #[serde(flatten)]
    pub(super) progress: RequestProgress,

    #[serde(skip_serializing_if = "Option::is_none")]
    provider_cost: Option<RequestCost>,

    estimated_items: Option<usize>,
}

#[derive(Debug, Serialize)]
pub(super) struct RetrievalReport {
    #[serde(flatten)]
    state: RetrievalState,

    output: PathBuf,

    version: u8,

    dataset: CollectionId,

    requests: Vec<RequestReport>,
}

impl RetrievalReport {
    pub(super) fn new(spec: &RetrievalSpec, plan: &[PlannedRequest]) -> Self {
        Self {
            version: 3,
            dataset: spec.dataset().clone(),
            output: final_output(spec, plan),
            state: RetrievalState::Downloading,
            requests: plan
                .iter()
                .enumerate()
                .map(|(index, request)| RequestReport {
                    number: index + 1,
                    output: request.output().to_path_buf(),
                    estimated_items: request.estimated_items(),
                    provider_cost: request.provider_cost().cloned(),
                    request: request.selection().clone(),
                    progress: RequestProgress::Planned,
                })
                .collect(),
        }
    }

    pub(super) fn failed(
        &mut self,
        phase: FailurePhase,
        error: &anyhow::Error,
        retained_parts: Vec<PathBuf>,
    ) {
        self.state = RetrievalState::Failed {
            phase,
            error: format!("{error:#}"),
            retained_parts,
        };
    }

    pub(super) fn completed(&mut self, final_output: PathBuf) {
        self.state = RetrievalState::Completed { final_output };
    }

    pub(super) fn assembling(&mut self) {
        self.state = RetrievalState::Assembling;
    }
}

#[derive(Debug, Serialize)]
pub(super) struct SubmissionProgress {
    job_id: JobId,

    submitted_ms: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct ProcessingProgress {
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,

    #[serde(flatten)]
    submission: SubmissionProgress,

    processing_ms: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct CompletionProgress {
    #[serde(flatten)]
    processing: ProcessingProgress,

    download_ms: u64,

    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_per_second: Option<u64>,
}

pub(super) fn update_report(
    report: &mut Option<RetrievalReport>,
    index: usize,
    update: impl FnOnce(&mut RequestReport),
) {
    if let Some(report) = report {
        update(&mut report.requests[index]);
    }
}

pub(super) fn update_progress(
    report: &mut Option<RetrievalReport>,
    index: usize,
    update: impl FnOnce(RequestProgress) -> RequestProgress,
) {
    update_report(report, index, |entry| {
        transition_progress(&mut entry.progress, update);
    });
}

pub(super) fn event_log_path(path: &Path) -> PathBuf {
    let mut filename = path.as_os_str().to_os_string();
    filename.push(".events.jsonl");
    PathBuf::from(filename)
}

pub(super) fn transition_progress(
    progress: &mut RequestProgress,
    update: impl FnOnce(RequestProgress) -> RequestProgress,
) {
    let current = std::mem::replace(progress, RequestProgress::Planned);
    *progress = update(current);
}

pub(super) async fn write_report_async(
    path: &Path,
    report: &RetrievalReport,
    overwrite: bool,
) -> Result<()> {
    let mut contents = serde_json::to_string_pretty(report)?;
    contents.push('\n');
    write_atomic_async(path, contents, overwrite).await
}

pub(super) async fn append_report_event(
    path: Option<&Path>,
    report: Option<&RetrievalReport>,
    index: usize,
) -> Result<()> {
    if let (Some(path), Some(report)) = (path, report) {
        let entry = &report.requests[index];
        let mut event = serde_json::to_vec(&ReportEvent {
            number: entry.number,
            progress: &entry.progress,
        })?;
        event.push(b'\n');
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .with_context(|| format!("failed to open report journal {}", path.display()))?;
            file.write_all(&event)
                .and_then(|()| file.sync_all())
                .with_context(|| format!("failed to append report journal {}", path.display()))
        })
        .await??;
    }
    Ok(())
}

pub(super) async fn persist_after_error(
    path: Option<&Path>,
    journal: Option<&Path>,
    report: Option<&RetrievalReport>,
    index: usize,
    error: anyhow::Error,
) -> anyhow::Error {
    if let Err(report_error) = append_report_event(journal, report, index).await {
        eprintln!(
            "{} failed to update report journal: {report_error:#}",
            "Warning:".yellow().bold()
        );
    }
    if let (Some(path), Some(report)) = (path, report)
        && let Err(report_error) = write_report_async(path, report, true).await
    {
        eprintln!(
            "{} failed to update report: {report_error:#}",
            "Warning:".yellow().bold()
        );
    }
    error
}

pub(super) async fn persist_report_best_effort(
    path: Option<&Path>,
    report: Option<&RetrievalReport>,
    description: &str,
) {
    if let (Some(path), Some(report)) = (path, report)
        && let Err(error) = write_report_async(path, report, true).await
    {
        eprintln!(
            "{} failed to save report {description}: {error:#}",
            "Warning:".yellow().bold()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ecmwf_datastores_cli::plan::build_plan;

    #[tokio::test]
    async fn journal_records_job_id_before_final_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.json");
        let journal = event_log_path(&path);
        let spec = RetrievalSpec::parse(
            "dataset = 'future-dataset'\n[request]\nvariable = ['temperature']\n",
        )
        .unwrap();
        let plan = build_plan(&spec).unwrap();
        let mut report = Some(RetrievalReport::new(&spec, &plan));
        write_report_async(&path, report.as_ref().unwrap(), false)
            .await
            .unwrap();
        write_atomic_async(&journal, String::new(), false)
            .await
            .unwrap();

        update_progress(&mut report, 0, |progress| {
            progress.submitted(JobId::parse("test-job").unwrap(), 12)
        });
        append_report_event(Some(&journal), report.as_ref(), 0)
            .await
            .unwrap();

        let event: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&journal).unwrap().trim()).unwrap();
        assert_eq!(event["job_id"], "test-job");
        assert_eq!(event["status"], "submitted");
        assert_eq!(event["number"], 1);
        assert!(event.get("request").is_none());
        assert!(event.get("output").is_none());
        let snapshot: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(snapshot["requests"][0]["status"], "planned");
    }

    #[test]
    fn completed_progress_preserves_all_stage_data() {
        let progress = RequestProgress::Planned
            .submitted(JobId::parse("test-job").unwrap(), 12)
            .processed(34, Some(1_000))
            .completed(56, Some(1_024), Some(18));

        let value = serde_json::to_value(progress).unwrap();

        assert_eq!(
            value,
            serde_json::json!({
                "status": "completed",
                "job_id": "test-job",
                "submitted_ms": 12,
                "processing_ms": 34,
                "download_ms": 56,
                "bytes": 1_024,
                "bytes_per_second": 18,
            })
        );
    }

    #[test]
    fn retrieval_report_exposes_top_level_lifecycle() {
        let spec = RetrievalSpec::parse(
            "dataset = 'future-dataset'\n[request]\nvariable = ['temperature']\n",
        )
        .unwrap();
        let plan = build_plan(&spec).unwrap();
        let mut report = RetrievalReport::new(&spec, &plan);
        let initial = serde_json::to_value(&report).unwrap();
        assert_eq!(initial["version"], 3);
        assert_eq!(initial["status"], "downloading");

        let error = anyhow::anyhow!("assembly conflict");
        report.failed(
            FailurePhase::Assembly,
            &error,
            vec![PathBuf::from("part.nc")],
        );
        let failed = serde_json::to_value(report).unwrap();
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["phase"], "assembly");
        assert_eq!(failed["retained_parts"], serde_json::json!(["part.nc"]));
    }

    #[test]
    fn stage_specific_failure_preserves_error_wire_status() {
        let progress = RequestProgress::Planned
            .submitted(JobId::parse("test-job").unwrap(), 12)
            .processing_failed(34, "failed".into());

        let value = serde_json::to_value(progress).unwrap();

        assert_eq!(value["status"], "error");
        assert_eq!(value["job_id"], "test-job");
        assert_eq!(value["submitted_ms"], 12);
        assert_eq!(value["processing_ms"], 34);
        assert_eq!(value["error"], "failed");
        assert!(value.get("download_ms").is_none());
    }
}
