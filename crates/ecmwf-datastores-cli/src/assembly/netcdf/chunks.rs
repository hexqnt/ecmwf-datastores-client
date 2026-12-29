//! Compress complete chunks outside the HDF5 lock, then commit them in source order.
use std::{collections::HashMap, ffi::CString, ops::Range, path::Path, thread};

use anyhow::{Context, Result, ensure};
use hdf5_metno_sys::{
    LOCK,
    h5::herr_t,
    h5d::{H5Dclose, H5Dopen2, H5Dwrite_chunk},
    h5f::{H5F_ACC_RDWR, H5Fclose, H5Fopen},
    h5i::hid_t,
    h5p::H5P_DEFAULT,
};
use netcdf::{Variable, types::NcVariableType};
use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use zstd_safe::{CCtx, compress_bound, zstd_sys};

use super::{ChunkGrid, VariablePlan, packing::Encoder};
use crate::config::CompressionLevel;

const CHUNK_BYTES: usize = 1024 * 1024;
const MEMORY_BUDGET: usize = 512 * 1024 * 1024;

struct Handle {
    id: hid_t,
    close: unsafe extern "C" fn(hid_t) -> herr_t,
}

impl Handle {
    fn new(id: hid_t, close: unsafe extern "C" fn(hid_t) -> herr_t) -> Result<Self> {
        ensure!(id >= 0, "failed to open HDF5 chunk resource");
        Ok(Self { id, close })
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _guard = LOCK.lock();
        // SAFETY: this handle owns the ID and its matching close function.
        unsafe {
            (self.close)(self.id);
        }
    }
}

pub(super) type Layouts<'a> = HashMap<&'a str, Layout>;

pub(super) struct Layout {
    name: CString,
    shape: Vec<usize>,
    chunks: Vec<usize>,
    width: usize,
    bytes: usize,
}

impl Layout {
    pub(super) fn new(
        name: CString,
        var: &VariablePlan,
        shape: Vec<usize>,
        width: usize,
    ) -> Option<Self> {
        if shape.is_empty()
            || shape.contains(&0)
            || !matches!(
                var.variable_type,
                NcVariableType::Int(_) | NcVariableType::Float(_)
            )
            || var.is_coordinate()
        {
            return None;
        }
        let mut chunks = shape.clone();
        if chunks.len() >= 3 {
            chunks[0] = 1;
        }
        ChunkGrid::limit_shape(&mut chunks, CHUNK_BYTES / width);
        Some(Self {
            name,
            shape,
            bytes: width * chunks.iter().product::<usize>(),
            chunks,
            width,
        })
    }

    pub(super) fn chunks(&self) -> &[usize] {
        &self.chunks
    }

    fn chunk_count(&self) -> usize {
        self.shape
            .iter()
            .zip(&self.chunks)
            .map(|(len, chunk)| len.div_ceil(*chunk))
            .fold(1, usize::saturating_mul)
    }

    fn grid(&self, ranges: &[Range<usize>]) -> Option<ChunkGrid> {
        // Shared boundary chunks need HDF5's read-modify-write path.
        if ranges.len() != self.shape.len()
            || ranges
                .iter()
                .zip(&self.chunks)
                .zip(&self.shape)
                .any(|((r, c), &len)| {
                    r.is_empty()
                        || r.end > len
                        || r.start % c != 0
                        || (r.end != len && r.end % c != 0)
                })
            || ranges.iter().zip(&self.chunks).all(|(r, c)| r.len() <= *c)
        {
            return None;
        }
        Some(ChunkGrid {
            shape: ranges.iter().map(Range::len).collect(),
            starts: vec![0; ranges.len()],
            finished: false,
            chunk_shape: self.chunks.clone(),
        })
    }
}

pub(super) struct Writer<'a> {
    layouts: Layouts<'a>,
    file: Handle,
    pool: ThreadPool,
    level: i32,
    slots: Vec<Slot>,
    samples: Vec<f64>,
}

struct Slot {
    offset: Vec<u64>,
    input: Vec<u8>,
    shuffled: Vec<u8>,
    output: Vec<u8>,
    context: CCtx<'static>,
}

impl Slot {
    fn new() -> Result<Self> {
        Ok(Self {
            offset: Vec::new(),
            input: Vec::new(),
            shuffled: Vec::new(),
            output: Vec::new(),
            context: CCtx::try_create().context("failed to allocate Zstd context")?,
        })
    }

    fn read(
        &mut self,
        source: &Variable<'_>,
        grid: &mut ChunkGrid,
        ranges: &[Range<usize>],
        counts: &mut Vec<usize>,
        layout: &Layout,
        packed: Option<(&Encoder<'_>, &mut Vec<f64>)>,
    ) -> Result<()> {
        self.offset.clear();
        self.offset.extend(
            grid.starts
                .iter()
                .zip(ranges)
                .map(|(start, r)| (start + r.start) as u64),
        );
        counts.clear();
        counts.extend(grid.extents().map(|(_, count)| count));
        let bytes = layout.width * counts.iter().product::<usize>();
        self.input.resize(layout.bytes, 0);
        let extents = (grid.starts.as_slice(), counts.as_slice());
        if let Some((encoder, samples)) = packed {
            samples.resize(bytes / layout.width, 0.0);
            source.get_values_into(samples, extents)?;
            encoder.encode_bytes(samples, &mut self.input[..bytes])?;
        } else {
            source.get_raw_values_into(&mut self.input[..bytes], extents)?;
        }
        self.input[bytes..].fill(0);
        grid.advance();
        Ok(())
    }

    fn compress(&mut self, width: usize, level: i32) -> Result<()> {
        let input = if width == 1 {
            &self.input
        } else {
            self.shuffled.resize(self.input.len(), 0);
            let count = self.input.len() / width;
            for (byte, plane) in self.shuffled.chunks_exact_mut(count).enumerate() {
                for (dst, value) in plane.iter_mut().zip(self.input.chunks_exact(width)) {
                    *dst = value[byte];
                }
            }
            &self.shuffled
        };
        self.output.clear();
        self.output.reserve_exact(compress_bound(self.input.len()));
        self.context
            .compress(&mut self.output, input, level)
            .map_err(|code| {
                anyhow::anyhow!(
                    "Zstd compression failed: {}",
                    zstd_safe::get_error_name(code)
                )
            })?;
        Ok(())
    }
}

impl<'a> Writer<'a> {
    pub(super) fn new(
        path: &Path,
        compression: CompressionLevel,
        layouts: Layouts<'a>,
    ) -> Result<Option<Self>> {
        let max_chunks = layouts
            .values()
            .map(Layout::chunk_count)
            .max()
            .unwrap_or_default();
        if max_chunks < 2 || cfg!(target_endian = "big") {
            return Ok(None);
        }
        let level = i32::from(compression.get());
        // SAFETY: these pure estimates use the same known input size and no dictionary.
        let memory = unsafe {
            let params = zstd_sys::ZSTD_getCParams(level, CHUNK_BYTES as u64, 0);
            zstd_sys::ZSTD_estimateCCtxSize_usingCParams(params)
        };
        let per_worker = memory.saturating_add(3 * compress_bound(CHUNK_BYTES));
        let workers = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MEMORY_BUDGET / per_worker)
            .min(max_chunks);
        if workers < 2 {
            return Ok(None);
        }
        let Ok(pool) = ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|i| format!("zstd-{i}"))
            .build()
        else {
            return Ok(None);
        };
        let path = CString::new(path.as_os_str().as_encoded_bytes())?;
        let _guard = LOCK.lock();
        // SAFETY: the NetCDF file is open for writing and the path lives through the call.
        let file = Handle::new(
            unsafe { H5Fopen(path.as_ptr(), H5F_ACC_RDWR, H5P_DEFAULT) },
            H5Fclose,
        )?;
        Ok(Some(Self {
            layouts,
            file,
            pool,
            level,
            slots: Vec::with_capacity(workers),
            samples: Vec::new(),
        }))
    }

    pub(super) fn write(
        &mut self,
        name: &str,
        source: &Variable<'_>,
        ranges: &[Range<usize>],
        encoder: Option<&Encoder<'_>>,
    ) -> Result<bool> {
        let Some(layout) = self.layouts.get(name) else {
            return Ok(false);
        };
        let Some(mut grid) = layout.grid(ranges) else {
            return Ok(false);
        };
        let width = layout.width;
        let dataset = {
            let _guard = LOCK.lock();
            // SAFETY: the file remains open and the dataset name is NUL terminated.
            Handle::new(
                unsafe { H5Dopen2(self.file.id, layout.name.as_ptr(), H5P_DEFAULT) },
                H5Dclose,
            )?
        };
        let mut counts = Vec::with_capacity(ranges.len());
        while !grid.finished {
            let mut used = 0;
            while !grid.finished && used < self.pool.current_num_threads() {
                if self.slots.len() == used {
                    self.slots.push(Slot::new()?);
                }
                self.slots[used].read(
                    source,
                    &mut grid,
                    ranges,
                    &mut counts,
                    layout,
                    encoder.map(|e| (e, &mut self.samples)),
                )?;
                used += 1;
            }
            let slots = &mut self.slots[..used];
            let level = self.level;
            self.pool.install(|| {
                slots
                    .par_iter_mut()
                    .try_for_each(|slot| slot.compress(width, level))
            })?;
            let _guard = LOCK.lock();
            for slot in slots {
                // SAFETY: offsets match the dataset rank and chunk boundaries. Mask zero means both filters were applied.
                ensure!(
                    unsafe {
                        H5Dwrite_chunk(
                            dataset.id,
                            H5P_DEFAULT,
                            0,
                            slot.offset.as_ptr(),
                            slot.output.len(),
                            slot.output.as_ptr().cast(),
                        )
                    } >= 0,
                    "failed to write compressed NetCDF chunk"
                );
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netcdf::types::IntType;

    #[test]
    fn only_complete_chunks_and_dataset_edges_allow_direct_writes() {
        let variable = VariablePlan {
            name: "field".into(),
            dimensions: vec!["y".into(), "x".into()],
            attributes: Vec::new(),
            variable_type: NcVariableType::Int(IntType::I32),
        };
        let layout = Layout::new(
            CString::new("field").unwrap(),
            &variable,
            vec![1025, 512],
            4,
        )
        .unwrap();
        assert_eq!(layout.chunk_count(), 3);
        assert!(layout.grid(&[0..1024, 0..512]).is_some());
        assert!(layout.grid(&[512..1025, 0..512]).is_some());
        assert!(layout.grid(&[0..1023, 0..512]).is_none());
        assert!(layout.grid(&[1..1025, 0..512]).is_none());
        assert!(layout.grid(&[0..1025, 0..511]).is_none());
    }
}
