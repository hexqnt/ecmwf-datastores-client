use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use ecmwf_datastores_client::Selection;
use tempfile::Builder;

#[cfg(feature = "netcdf-assembly")]
use self::netcdf::merge_netcdf;

#[cfg(feature = "netcdf-assembly")]
mod netcdf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Grib,

    Netcdf,
}

#[cfg(not(feature = "netcdf-assembly"))]
fn merge_netcdf(_parts: &[PathBuf], _output: &Path) -> Result<()> {
    bail!(
        "NetCDF assembly is disabled; rebuild ecmwf-datastores-cli with the `netcdf-assembly` feature"
    )
}

fn detect_format(parts: &[PathBuf]) -> Result<Format> {
    let mut detected = None;
    for part in parts {
        let mut header = [0_u8; 8];
        File::open(part)
            .with_context(|| format!("failed to open downloaded part {}", part.display()))?
            .read_exact(&mut header)
            .with_context(|| format!("downloaded part {} is too short", part.display()))?;
        let format = if header.starts_with(b"GRIB") {
            Format::Grib
        } else if header.starts_with(b"CDF\x01")
            || header.starts_with(b"CDF\x02")
            || header.starts_with(b"CDF\x05")
            || header == *b"\x89HDF\r\n\x1a\n"
        {
            Format::Netcdf
        } else {
            bail!(
                "downloaded part {} is neither an unarchived GRIB nor a NetCDF file",
                part.display()
            );
        };
        if let Some(previous) = detected {
            ensure!(
                previous == format,
                "downloaded parts contain a mixture of GRIB and NetCDF files"
            );
        }
        detected = Some(format);
    }
    detected.context("cannot assemble an empty download plan")
}

fn concatenate_grib(parts: &[PathBuf], output: &Path) -> Result<()> {
    let mut output = OpenOptions::new().write(true).truncate(true).open(output)?;
    for part in parts {
        let mut input = File::open(part)?;
        io::copy(&mut input, &mut output)
            .with_context(|| format!("failed to append GRIB part {}", part.display()))?;
    }
    Ok(())
}

fn assemble_blocking(parts: &[PathBuf], target: &Path, overwrite: bool) -> Result<PathBuf> {
    let format = detect_format(parts)?;
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create assembly directory {}", parent.display()))?;
    let temporary = Builder::new()
        .prefix(".ecmwf-assembly-")
        .tempfile_in(parent)
        .with_context(|| format!("failed to create assembly file in {}", parent.display()))?;
    let temporary = temporary.into_temp_path();

    match format {
        Format::Grib => concatenate_grib(parts, &temporary)?,
        Format::Netcdf => merge_netcdf(parts, &temporary)?,
    }
    OpenOptions::new()
        .write(true)
        .open(&temporary)
        .context("failed to reopen temporary assembled output")?
        .sync_all()
        .context("failed to sync temporary assembled output")?;

    if overwrite {
        temporary.persist(target)
    } else {
        temporary.persist_noclobber(target)
    }
    .map_err(|error| error.error)
    .with_context(|| format!("failed to save assembled output to {}", target.display()))?;

    for part in parts {
        if let Err(error) = fs::remove_file(part) {
            eprintln!(
                "warning: failed to remove assembled part {}: {error}",
                part.display()
            );
        }
    }
    Ok(target.to_path_buf())
}

/// Ensures that a multipart request asks the provider for unarchived parts.
///
/// # Errors
///
/// Returns an error when `download_format` is present and is not `unarchived`.
pub fn validate_multipart_request(request: &Selection) -> Result<()> {
    let Some(value) = request.as_map().get("download_format") else {
        return Ok(());
    };
    ensure!(
        value.as_str() == Some("unarchived"),
        "multipart output requires `download_format = \"unarchived\"`"
    );
    Ok(())
}

/// Assembles ordered `GRIB` or `NetCDF` parts into one output file.
///
/// The work runs on Tokio's blocking pool. Successfully assembled input parts
/// are removed after the output has been committed.
///
/// # Errors
///
/// Returns an error when the inputs are incompatible, an input or output cannot
/// be read or written, or an existing target may not be replaced.
pub async fn assemble(parts: Vec<PathBuf>, target: PathBuf, overwrite: bool) -> Result<PathBuf> {
    if parts.len() == 1 {
        return parts.into_iter().next().context("one part is present");
    }
    tokio::task::spawn_blocking(move || assemble_blocking(&parts, &target, overwrite))
        .await
        .context("output assembly task failed")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concatenates_grib_parts_and_removes_them() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join(".result.part-1.grib");
        let second = directory.path().join(".result.part-2.grib");
        let target = directory.path().join("result.grib");
        fs::write(&first, b"GRIBaaaa").unwrap();
        fs::write(&second, b"GRIBbbbb").unwrap();

        assemble_blocking(&[first.clone(), second.clone()], &target, false).unwrap();

        assert_eq!(fs::read(target).unwrap(), b"GRIBaaaaGRIBbbbb");
        assert!(!first.exists());
        assert!(!second.exists());
    }

    #[test]
    fn creates_assembly_output_directory() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.grib");
        let second = directory.path().join("second.grib");
        let target = directory.path().join("nested/output.grib");
        fs::write(&first, b"GRIBaaaa").unwrap();
        fs::write(&second, b"GRIBbbbb").unwrap();

        assemble_blocking(&[first, second], &target, false).unwrap();

        assert_eq!(fs::read(target).unwrap(), b"GRIBaaaaGRIBbbbb");
    }

    #[test]
    fn existing_output_preserves_grib_parts() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join(".result.part-1.grib");
        let second = directory.path().join(".result.part-2.grib");
        let target = directory.path().join("result.grib");
        fs::write(&first, b"GRIBaaaa").unwrap();
        fs::write(&second, b"GRIBbbbb").unwrap();
        fs::write(&target, b"existing").unwrap();

        assert!(assemble_blocking(&[first.clone(), second.clone()], &target, false).is_err());

        assert_eq!(fs::read(target).unwrap(), b"existing");
        assert!(first.exists());
        assert!(second.exists());
    }
}
