//! The safe `NetCDF` API does not expose custom filters, which must be set at variable definition.
use std::{
    ffi::{CStr, CString},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use netcdf_sys::{
    NC_CHUNKED, NC_DOUBLE, NC_INT, NC_NOWRITE, NC_SHORT, NC_WRITE, libnetcdf_lock, nc_close,
    nc_copy_att, nc_def_var, nc_def_var_chunking, nc_def_var_filter, nc_inq_dimid, nc_inq_varid,
    nc_inq_vartype, nc_open, nc_put_att_double, nc_put_att_int, nc_strerror,
};

use super::{
    Definition, DimensionPlan,
    chunks::{Layout, Layouts},
    packing, zstd,
};
use crate::config::{CompressionLevel, PackedType};

fn check(status: i32) -> Result<()> {
    // SAFETY: nc_strerror returns a static NUL-terminated message.
    ensure!(
        status == 0,
        "NetCDF: {}",
        unsafe { CStr::from_ptr(nc_strerror(status)) }.to_string_lossy()
    );
    Ok(())
}

fn with_file(path: &Path, mode: i32, run: impl FnOnce(i32) -> Result<()>) -> Result<()> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut id = 0;
    // SAFETY: the caller holds libnetcdf_lock and path is NUL terminated.
    check(unsafe { nc_open(path.as_ptr(), mode, &raw mut id) })?;
    let result = run(id);
    // SAFETY: the file is owned by this scope and no handles escape.
    let closed = check(unsafe { nc_close(id) });
    result.and(closed)
}

pub(super) fn define<'a>(
    output: &Path,
    variables: &[Definition<'a>],
    dimensions: &[DimensionPlan],
    level: CompressionLevel,
) -> Result<Layouts<'a>> {
    let mut layouts = Layouts::new();
    let _guard = libnetcdf_lock.lock();
    with_file(output, NC_WRITE, |dest| {
        for group in variables.chunk_by(|a, b| a.path == b.path) {
            with_file(group[0].path, NC_NOWRITE, |src| {
                for definition in group {
                    let variable = definition.variable;
                    let layout = define_variable(dest, src, definition, dimensions, level)
                        .with_context(|| {
                            format!("failed to define variable `{}`", variable.name)
                        })?;
                    if let Some(layout) = layout {
                        layouts.insert(variable.name.as_str(), layout);
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    })?;
    Ok(layouts)
}

fn define_variable(
    dest: i32,
    src: i32,
    definition: &Definition<'_>,
    dimensions: &[DimensionPlan],
    level: CompressionLevel,
) -> Result<Option<Layout>> {
    let var = definition.variable;
    let rule = definition.packing.as_ref().map(|plan| plan.rule);
    let name = CString::new(var.name.as_str())?;
    let mut ids = vec![0; var.dimensions.len()];
    let mut shape = Vec::with_capacity(ids.len());
    for (id, dim) in ids.iter_mut().zip(&var.dimensions) {
        let plan = dimensions
            .iter()
            .find(|d| d.name == *dim)
            .context("missing dimension")?;
        shape.push(plan.len);
        let dim = CString::new(dim.as_str())?;
        // SAFETY: dest is open under the NetCDF lock and id is writable.
        check(unsafe { nc_inq_dimid(dest, dim.as_ptr(), id) })?;
    }
    let (mut original, mut kind, mut id) = (0, 0, 0);
    // SAFETY: both files remain open, ids contains exactly rank dimension IDs, and all names are NUL terminated.
    unsafe {
        check(nc_inq_varid(src, name.as_ptr(), &raw mut original))?;
        match rule.map(|r| r.data_type) {
            Some(PackedType::I16) => kind = NC_SHORT,
            Some(PackedType::I32) => kind = NC_INT,
            None => check(nc_inq_vartype(src, original, &raw mut kind))?,
        }
        check(nc_def_var(
            dest,
            name.as_ptr(),
            kind,
            i32::try_from(ids.len())?,
            ids.as_ptr(),
            &raw mut id,
        ))?;
        if let Some(rule) = rule {
            // NetCDF converts the single i32 fill value to the declared variable type.
            let fill = rule.data_type.fill();
            check(nc_put_att_int(
                dest,
                id,
                c"_FillValue".as_ptr(),
                kind,
                1,
                &raw const fill,
            ))?;
            for (key, value) in [
                (c"scale_factor", rule.scale_factor),
                (c"add_offset", rule.add_offset),
            ] {
                check(nc_put_att_double(
                    dest,
                    id,
                    key.as_ptr(),
                    NC_DOUBLE,
                    1,
                    &raw const value,
                ))?;
            }
        }
        for (attr, _) in &var.attributes {
            if rule.is_some() && packing::replaced_attribute(attr) {
                continue;
            }
            let attr = CString::new(attr.as_str())?;
            check(nc_copy_att(src, original, attr.as_ptr(), dest, id))?;
        }
    }
    if !level.enabled() {
        return Ok(None);
    }
    let width = rule.map_or_else(|| var.variable_type.size(), |r| r.data_type.width());
    let Some(layout) = Layout::new(name, var, shape, width) else {
        return Ok(None);
    };
    let level = u32::from(level.get());
    // SAFETY: shape has one entry per dimension. Shuffle has no parameters and Zstd has one.
    unsafe {
        check(nc_def_var_chunking(
            dest,
            id,
            NC_CHUNKED,
            layout.chunks().as_ptr(),
        ))?;
        check(nc_def_var_filter(dest, id, 2, 0, std::ptr::null()))?;
        check(nc_def_var_filter(
            dest,
            id,
            zstd::FILTER_ID,
            1,
            &raw const level,
        ))?;
    }
    Ok(Some(layout))
}

#[cfg(test)]
pub(super) fn check_filters(path: &Path) -> Result<()> {
    use netcdf_sys::{nc_inq_var_filter_ids, nc_inq_var_filter_info};
    let _guard = libnetcdf_lock.lock();
    with_file(path, NC_NOWRITE, |file| {
        let mut id = 0;
        let mut count = 0;
        let mut level = 0;
        let mut filters = [0; 2];
        // SAFETY: query sizes before filling the fixed arrays, with the file locked throughout.
        unsafe {
            check(nc_inq_varid(file, c"temperature".as_ptr(), &raw mut id))?;
            check(nc_inq_var_filter_ids(
                file,
                id,
                &raw mut count,
                std::ptr::null_mut(),
            ))?;
            ensure!(count == filters.len(), "expected two filters");
            check(nc_inq_var_filter_ids(
                file,
                id,
                &raw mut count,
                filters.as_mut_ptr(),
            ))?;
            ensure!(
                filters == [2, zstd::FILTER_ID],
                "unexpected filter pipeline"
            );
            check(nc_inq_var_filter_info(
                file,
                id,
                zstd::FILTER_ID,
                &raw mut count,
                std::ptr::null_mut(),
            ))?;
            ensure!(count == 1, "expected one Zstd parameter");
            check(nc_inq_var_filter_info(
                file,
                id,
                zstd::FILTER_ID,
                &raw mut count,
                &raw mut level,
            ))?;
            ensure!(level == 22, "incorrect Zstd level");
        }
        Ok(())
    })
}
