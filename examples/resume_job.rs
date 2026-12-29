use std::{env, path::PathBuf};

use ecmwf_datastores_client::error::Result;
use ecmwf_datastores_client::{Client, Credentials, ExistingTarget, JobId};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let job_id = args
        .next()
        .expect("pass a job id: cargo run --example resume_job <job-id> [target]");
    let target = args.next().map(PathBuf::from);

    let client = Client::from_credentials(Credentials::from_cdsapirc()?)?;
    let job_id = JobId::parse(&job_id)?;
    let mut remote = client.job(&job_id)?;
    let results = remote.wait_for_results().await?;

    let target = target.unwrap_or_else(|| results.suggested_filename());
    let saved = results.download_to(target, ExistingTarget::Error).await?;

    println!("downloaded {}", saved.display());
    Ok(())
}
