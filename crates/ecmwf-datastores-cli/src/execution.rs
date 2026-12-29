use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use colored::Colorize as _;
#[cfg(test)]
use ecmwf_datastores_cli::plan::build_plan;
use ecmwf_datastores_cli::{
    config::{ExecutionConfig, RetrievalSpec},
    plan::{PlannedRequest, final_output},
};
use ecmwf_datastores_client::{Client, CollectionId, Job, JobId, JobResults};
use tokio::task::JoinSet;

use super::{
    Connection, adaptive_plan, assembly, ensure_distinct_targets, ensure_targets_available,
    existing_target, print_retrieval_plan,
    progress::{DownloadBar, PipelineStatus, ProgressDisplay, ProgressMode},
    write_atomic_async,
};

use report::{
    FailurePhase, RequestProgress, RetrievalReport, append_report_event, event_log_path,
    persist_after_error, persist_report_best_effort, transition_progress, update_progress,
    update_report, write_report_async,
};

mod report;

type StageResult<T> = std::result::Result<T, ecmwf_datastores_client::error::Error>;

type ProcessingOutcome = StageOutcome<JobResults>;

type DownloadOutcome = StageOutcome<Downloaded>;

type FailureTransition = fn(RequestProgress, u64, String) -> RequestProgress;

struct Execution<'a> {
    client: &'a Client,

    limits: ExecutionConfig,

    dataset: &'a CollectionId,

    progress: &'a ProgressDisplay,

    overwrite: bool,

    report_path: Option<&'a Path>,

    journal_path: Option<&'a Path>,
}

impl Execution<'_> {
    async fn run(
        &self,
        plan: &[PlannedRequest],
        report: &mut Option<RetrievalReport>,
    ) -> Result<()> {
        let mut next = 0;
        let mut submission = JoinSet::new();
        let mut processing = JoinSet::new();
        let mut ready_downloads: VecDeque<ReadyDownload> = VecDeque::new();
        let mut downloads = JoinSet::new();
        let mut completed = 0;

        loop {
            // Bound all submitted work that has not reached a download slot.
            // This applies backpressure without coupling ready downloads to an
            // in-flight submission.
            if next < plan.len()
                && submission.is_empty()
                && processing.len() + ready_downloads.len() < self.limits.max_active_jobs().get()
            {
                let index = next;
                self.progress.submitting(index + 1);
                submission.spawn(submit_request(
                    index,
                    self.client.clone(),
                    self.dataset.clone(),
                    plan[index].selection().clone(),
                ));
                next += 1;
            }
            while downloads.len() < self.limits.max_concurrent_downloads().get()
                && let Some(ready) = ready_downloads.pop_front()
            {
                let output = plan[ready.index].output().to_path_buf();
                let progress = self.progress.download(ready.index + 1, ready.bytes);
                downloads.spawn(download_result(ready, output, self.overwrite, progress));
            }

            self.progress.update_pipeline(PipelineStatus::new(
                completed,
                (!submission.is_empty()).then_some(next),
                processing.len(),
                ready_downloads.len(),
                downloads.len(),
            ));

            if next == plan.len()
                && submission.is_empty()
                && processing.is_empty()
                && ready_downloads.is_empty()
                && downloads.is_empty()
            {
                return Ok(());
            }

            tokio::select! {
                outcome = submission.join_next(), if !submission.is_empty() => {
                    let outcome = outcome
                        .expect("submission set is not empty")
                        .context("submission task failed")?;
                    let (index, job) = self.handle_submission(outcome, report).await?;
                    processing.spawn(wait_for_results(index, job));
                }
                outcome = processing.join_next(), if !processing.is_empty() => {
                    let result = outcome
                        .expect("processing set is not empty")
                        .context("processing task failed");
                    let result = match result {
                        Ok(outcome) => self.handle_processing(outcome, report).await,
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(ready) => ready_downloads.push_back(ready),
                        Err(error) => {
                            self.settle_submission(&mut submission, report).await;
                            return Err(error);
                        }
                    }
                }
                outcome = downloads.join_next(), if !downloads.is_empty() => {
                    let result = outcome
                        .expect("download set is not empty")
                        .context("download task failed");
                    let result = match result {
                        Ok(outcome) => self.handle_download(outcome, report).await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = result {
                        self.settle_submission(&mut submission, report).await;
                        return Err(error);
                    }
                    completed += 1;
                }
            }
        }
    }

    async fn fail(
        &self,
        report: &mut Option<RetrievalReport>,
        index: usize,
        elapsed: Duration,
        error: anyhow::Error,
        transition: FailureTransition,
    ) -> anyhow::Error {
        update_progress(report, index, |progress| {
            transition(progress, elapsed_ms(elapsed), format!("{error:#}"))
        });
        persist_after_error(
            self.report_path,
            self.journal_path,
            report.as_ref(),
            index,
            error,
        )
        .await
    }

    async fn handle_download(
        &self,
        outcome: DownloadOutcome,
        report: &mut Option<RetrievalReport>,
    ) -> Result<()> {
        let downloaded = match outcome.result {
            Ok(downloaded) => downloaded,
            Err(source) => {
                let error = anyhow::Error::new(source)
                    .context(format!("failed to download job {}", outcome.job_id));
                return Err(self
                    .fail(
                        report,
                        outcome.index,
                        outcome.elapsed,
                        error,
                        RequestProgress::download_failed,
                    )
                    .await);
            }
        };
        let bytes = downloaded.bytes.or_else(|| {
            fs::metadata(&downloaded.path)
                .ok()
                .map(|metadata| metadata.len())
        });
        update_report(report, outcome.index, |entry| {
            transition_progress(&mut entry.progress, |progress| {
                progress.completed(
                    elapsed_ms(outcome.elapsed),
                    bytes,
                    transfer_rate(bytes, outcome.elapsed),
                )
            });
            entry.output.clone_from(&downloaded.path);
        });
        append_report_event(self.journal_path, report.as_ref(), outcome.index).await?;
        self.progress.saved(&outcome.job_id, &downloaded.path);
        Ok(())
    }
    async fn handle_submission(
        &self,
        outcome: SubmissionOutcome,
        report: &mut Option<RetrievalReport>,
    ) -> Result<(usize, Job)> {
        let number = outcome.index + 1;
        let job = match outcome.result {
            Ok(job) => job,
            Err(source) => {
                let transition: FailureTransition = if matches!(
                    source,
                    ecmwf_datastores_client::error::Error::SubmissionUnknown(_)
                ) {
                    RequestProgress::submission_unknown
                } else {
                    RequestProgress::submission_failed
                };
                let error = anyhow::Error::new(source)
                    .context(format!("failed to submit request {number}"));
                return Err(self
                    .fail(report, outcome.index, outcome.elapsed, error, transition)
                    .await);
            }
        };
        update_progress(report, outcome.index, |progress| {
            progress.submitted(job.id().clone(), elapsed_ms(outcome.elapsed))
        });
        append_report_event(self.journal_path, report.as_ref(), outcome.index)
            .await
            .with_context(|| {
                format!(
                    "job {} was submitted but its report event could not be saved",
                    job.id()
                )
            })?;
        self.progress.submitted(number, job.id());
        Ok((outcome.index, job))
    }
    async fn handle_processing(
        &self,
        outcome: ProcessingOutcome,
        report: &mut Option<RetrievalReport>,
    ) -> Result<ReadyDownload> {
        let results = match outcome.result {
            Ok(results) => results,
            Err(source) => {
                let error = anyhow::Error::new(source)
                    .context(format!("job {} did not produce a result", outcome.job_id));
                return Err(self
                    .fail(
                        report,
                        outcome.index,
                        outcome.elapsed,
                        error,
                        RequestProgress::processing_failed,
                    )
                    .await);
            }
        };
        let bytes = results.asset().file_size();
        update_progress(report, outcome.index, |progress| {
            progress.processed(elapsed_ms(outcome.elapsed), bytes)
        });
        append_report_event(self.journal_path, report.as_ref(), outcome.index).await?;
        Ok(ReadyDownload {
            index: outcome.index,
            job_id: outcome.job_id,
            results,
            bytes,
        })
    }

    async fn settle_submission(
        &self,
        submission: &mut JoinSet<SubmissionOutcome>,
        report: &mut Option<RetrievalReport>,
    ) {
        let Some(outcome) = submission.join_next().await else {
            return;
        };
        let result = match outcome.context("submission task failed") {
            Ok(outcome) => self.handle_submission(outcome, report).await.map(|_| ()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!(
                "{} an in-flight submission also failed: {error:#}",
                "Warning:".yellow().bold()
            );
        }
    }
}

struct Downloaded {
    path: PathBuf,

    bytes: Option<u64>,
}

struct StageOutcome<T> {
    index: usize,

    job_id: JobId,

    result: StageResult<T>,

    elapsed: Duration,
}

struct ReadyDownload {
    index: usize,

    bytes: Option<u64>,

    job_id: JobId,

    results: JobResults,
}

struct SubmissionOutcome {
    index: usize,

    result: StageResult<Job>,

    elapsed: Duration,
}

fn elapsed_ms(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn transfer_rate(bytes: Option<u64>, elapsed: Duration) -> Option<u64> {
    let nanoseconds = elapsed.as_nanos();
    bytes.filter(|_| nanoseconds > 0).map(|bytes| {
        let rate = u128::from(bytes).saturating_mul(1_000_000_000) / nanoseconds;
        u64::try_from(rate).unwrap_or(u64::MAX)
    })
}

fn existing_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| path.exists()).cloned().collect()
}

async fn submit_request(
    index: usize,
    client: Client,
    dataset: CollectionId,
    selection: ecmwf_datastores_client::Selection,
) -> SubmissionOutcome {
    let started = Instant::now();
    let result = client.submit(&dataset, &selection).await;
    SubmissionOutcome {
        index,
        result,
        elapsed: started.elapsed(),
    }
}

async fn download_result(
    ready: ReadyDownload,
    output: PathBuf,
    overwrite: bool,
    mut progress: DownloadBar,
) -> DownloadOutcome {
    let started = Instant::now();
    let bytes = ready.bytes;
    let result = ready
        .results
        .download_to_with_progress(output, existing_target(overwrite), |update| {
            progress.update(update);
        })
        .await
        .map(|path| Downloaded { path, bytes });
    progress.finish();
    StageOutcome {
        index: ready.index,
        job_id: ready.job_id,
        elapsed: started.elapsed(),
        result,
    }
}

pub async fn retrieve_command(
    path: &Path,
    connection: &Connection,
    overwrite: bool,
    report_path: Option<&Path>,
    progress_mode: ProgressMode,
) -> Result<()> {
    let spec = RetrievalSpec::from_path(path)?;
    let client = connection.client()?;
    let plan = adaptive_plan(&spec, &client, progress_mode).await?;
    if plan.len() > 1 {
        assembly::validate_multipart_request(spec.request())?;
    }
    let final_output = final_output(&spec, &plan);
    let journal_path = report_path.map(event_log_path);
    let output_paths = plan
        .iter()
        .map(|request| request.output().to_path_buf())
        .collect::<Vec<_>>();
    let distinct_final_output = (plan.len() > 1).then_some(final_output.as_path());
    ensure_distinct_targets(
        output_paths
            .iter()
            .map(PathBuf::as_path)
            .chain(distinct_final_output)
            .chain(report_path)
            .chain(journal_path.as_deref()),
    )?;
    ensure_targets_available(
        output_paths
            .iter()
            .map(PathBuf::as_path)
            .chain(distinct_final_output),
        overwrite,
    )?;
    if let Some(path) = report_path {
        ensure_targets_available(
            std::iter::once(path).chain(journal_path.as_deref()),
            overwrite,
        )?;
    }
    print_retrieval_plan(&spec, &plan);
    let mut report = report_path.map(|_| RetrievalReport::new(&spec, &plan));
    if let (Some(path), Some(report)) = (report_path, report.as_ref()) {
        write_report_async(path, report, overwrite).await?;
    }
    if let Some(path) = journal_path.as_deref() {
        write_atomic_async(path, String::new(), overwrite).await?;
    }
    let progress = ProgressDisplay::new(plan.len(), progress_mode);

    let execution = Execution {
        client: &client,
        dataset: spec.dataset(),
        overwrite,
        report_path,
        journal_path: journal_path.as_deref(),
        limits: spec.execution(),
        progress: &progress,
    };
    if let Err(error) = execution.run(&plan, &mut report).await {
        progress.fail();
        if let Some(report) = &mut report {
            report.failed(
                FailurePhase::Downloading,
                &error,
                existing_paths(&output_paths),
            );
        }
        persist_report_best_effort(report_path, report.as_ref(), "after failure").await;
        return Err(error);
    }
    if let Err(error) = assemble_downloads(
        &output_paths,
        &final_output,
        overwrite,
        report_path,
        &mut report,
    )
    .await
    {
        progress.fail();
        return Err(error);
    }
    finish_retrieval(
        plan.len(),
        &final_output,
        report_path,
        &mut report,
        progress,
    )
    .await
}

async fn finish_retrieval(
    part_count: usize,
    final_output: &Path,
    report_path: Option<&Path>,
    report: &mut Option<RetrievalReport>,
    progress: ProgressDisplay,
) -> Result<()> {
    if let Some(report) = report.as_mut() {
        report.completed(final_output.to_path_buf());
    }
    if part_count > 1 {
        println!(
            "{} results to {}",
            "Saved".green().bold(),
            final_output.display().to_string().green()
        );
    }
    let (Some(path), Some(report)) = (report_path, report.as_ref()) else {
        progress.finish();
        return Ok(());
    };
    if let Err(error) = write_report_async(path, report, true).await {
        progress.fail();
        return Err(error);
    }
    progress.finish();
    println!(
        "{} report to {}",
        "Wrote".green().bold(),
        path.display().to_string().green()
    );
    Ok(())
}

async fn wait_for_results(index: usize, mut job: Job) -> ProcessingOutcome {
    let job_id = job.id().clone();
    let started = Instant::now();
    let result = job.wait_for_results().await;
    StageOutcome {
        index,
        job_id,
        elapsed: started.elapsed(),
        result,
    }
}

async fn assemble_downloads(
    output_paths: &[PathBuf],
    final_output: &Path,
    overwrite: bool,
    report_path: Option<&Path>,
    report: &mut Option<RetrievalReport>,
) -> Result<()> {
    if output_paths.len() > 1 {
        if let Some(report) = report.as_mut() {
            report.assembling();
        }
        persist_report_best_effort(report_path, report.as_ref(), "before assembly").await;
    }
    if let Err(error) =
        assembly::assemble(output_paths.to_vec(), final_output.to_path_buf(), overwrite).await
    {
        let error = error.context("failed to assemble downloaded parts");
        if let Some(report) = report.as_mut() {
            report.failed(FailurePhase::Assembly, &error, existing_paths(output_paths));
        }
        persist_report_best_effort(report_path, report.as_ref(), "after failure").await;
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn transfer_rate_uses_integer_bytes_per_second() {
        assert_eq!(
            transfer_rate(Some(1_000), Duration::from_millis(500)),
            Some(2_000)
        );
        assert_eq!(transfer_rate(None, Duration::from_secs(1)), None);
    }

    #[tokio::test]
    async fn starts_ready_download_while_next_submission_is_in_flight() {
        let (endpoint, requests, server) = pipeline_server().await;
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("result.nc");
        let spec = RetrievalSpec::parse(&format!(
            r#"
dataset = "derived-era5-single-levels-daily-statistics"
output = "{}"
[time]
start = "2025-01-01"
end = "2025-01-01"
[split]
max_items = 1
[request]
variable = ["2m_temperature", "surface_pressure", "total_precipitation"]
"#,
            output.display()
        ))
        .unwrap();
        let plan = build_plan(&spec).unwrap();
        assert_eq!(plan.len(), 3);
        let client = Client::builder(endpoint.parse().unwrap()).build().unwrap();
        let progress = ProgressDisplay::new(plan.len(), ProgressMode::Never);
        let execution = Execution {
            client: &client,
            dataset: spec.dataset(),
            overwrite: false,
            report_path: None,
            journal_path: None,
            limits: spec.execution(),
            progress: &progress,
        };

        execution.run(&plan, &mut None).await.unwrap();
        server.await.unwrap();

        let requests = requests.lock().unwrap().clone();
        let third_submission = requests
            .iter()
            .enumerate()
            .filter(|(_, request)| request.starts_with("POST "))
            .nth(2)
            .unwrap()
            .0;
        let first_download = requests
            .iter()
            .position(|request| request.starts_with("GET /asset/"))
            .unwrap();
        assert!(first_download < third_submission, "{requests:#?}");
    }

    async fn pipeline_server() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/api/", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let submissions = Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn(async move {
            let mut handlers = JoinSet::new();
            for _ in 0..12 {
                let (stream, _) = listener.accept().await.unwrap();
                let captured = Arc::clone(&captured);
                let submissions = Arc::clone(&submissions);
                handlers.spawn(handle_pipeline_request(stream, captured, submissions));
            }
            while let Some(result) = handlers.join_next().await {
                result.unwrap();
            }
        });
        (endpoint, requests, server)
    }

    async fn handle_pipeline_request(
        mut stream: tokio::net::TcpStream,
        requests: Arc<Mutex<Vec<String>>>,
        submissions: Arc<AtomicUsize>,
    ) {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0);
            request.extend_from_slice(&buffer[..read]);
        }
        let header_end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0);
            request.extend_from_slice(&buffer[..read]);
        }
        let request_line = headers.lines().next().unwrap().to_owned();
        requests.lock().unwrap().push(request_line.clone());

        let body = if request_line.starts_with("POST ") {
            let number = submissions.fetch_add(1, Ordering::SeqCst) + 1;
            if number == 2 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            format!(r#"{{"jobID":"job-{number}"}}"#)
        } else if request_line.contains("/results ") {
            let job_id = request_line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .split('/')
                .nth_back(1)
                .unwrap();
            format!(r#"{{"asset":{{"value":{{"href":"/asset/{job_id}","file:size":4}}}}}}"#)
        } else if request_line.starts_with("GET /asset/") {
            "DATA".to_owned()
        } else {
            let path = request_line.split_whitespace().nth(1).unwrap();
            let job_id = path
                .split('/')
                .next_back()
                .unwrap()
                .split('?')
                .next()
                .unwrap();
            format!(r#"{{"processID":"dataset","jobID":"{job_id}","status":"successful"}}"#)
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
}
