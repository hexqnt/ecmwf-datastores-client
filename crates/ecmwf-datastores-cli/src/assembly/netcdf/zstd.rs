use std::{cell::RefCell, ffi::c_void, sync::OnceLock};

use anyhow::{Result, ensure};
use hdf5_metno_sys::{
    LOCK,
    h5::{H5allocate_memory, H5free_memory},
    h5z::{H5Z_CLASS_T_VERS, H5Z_FLAG_REVERSE, H5Z_class2_t, H5Zregister},
};

pub(super) const FILTER_ID: u32 = 32_015;

pub(super) fn register() -> Result<()> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    ensure!(
        *REGISTERED.get_or_init(|| {
            let _guard = LOCK.lock();
            let filter = H5Z_class2_t {
                version: H5Z_CLASS_T_VERS.cast_signed(),
                id: FILTER_ID.cast_signed(),
                encoder_present: 1,
                decoder_present: 1,
                name: c"zstd".as_ptr(),
                can_apply: None,
                set_local: None,
                filter: Some(filter_chunk),
            };
            // SAFETY: HDF5 copies the descriptor. Its name and callback are static.
            unsafe { H5Zregister((&raw const filter).cast()) >= 0 }
        }),
        "failed to register the HDF5 Zstd filter"
    );
    Ok(())
}

// HDF5 may invoke the filter repeatedly for partial writes on the same thread.
thread_local! {
    static ENCODER: RefCell<Option<zstd_safe::CCtx<'static>>> = RefCell::new(zstd_safe::CCtx::try_create());
    static DECODER: RefCell<Option<zstd_safe::DCtx<'static>>> = RefCell::new(zstd_safe::DCtx::try_create());
}

fn with_context<T: 'static>(
    key: &'static std::thread::LocalKey<RefCell<Option<T>>>,
    run: impl FnOnce(&mut T) -> zstd_safe::SafeResult,
) -> Option<usize> {
    key.try_with(|cell| run(cell.try_borrow_mut().ok()?.as_mut()?).ok())
        .ok()
        .flatten()
}

unsafe extern "C" fn filter_chunk(
    flags: u32,
    count: usize,
    params: *const u32,
    len: usize,
    capacity: *mut usize,
    buffer: *mut *mut c_void,
) -> usize {
    if buffer.is_null() || capacity.is_null() || (count != 0 && params.is_null()) {
        return 0;
    }
    // SAFETY: HDF5 supplies a live allocation and writable buffer descriptors.
    let ptr = unsafe { *buffer };
    if ptr.is_null() || len == 0 || len > isize::MAX as usize {
        return 0;
    }
    // SAFETY: the first len bytes of the input are initialized by HDF5.
    let input = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    let decode = flags & H5Z_FLAG_REVERSE != 0;
    let size = if decode {
        let Ok(Some(bytes)) = zstd_safe::get_frame_content_size(input) else {
            return 0;
        };
        // HDF5 chunks must fit in four bytes of length metadata.
        let Ok(bytes) = u32::try_from(bytes) else {
            return 0;
        };
        bytes as usize
    } else {
        zstd_safe::compress_bound(len)
    };
    if size == 0 || size > isize::MAX as usize {
        return 0;
    }
    // SAFETY: request a separate, zero-initialized HDF5 allocation for the output slice.
    let out = unsafe { H5allocate_memory(size, 1) };
    if out.is_null() {
        return 0;
    }
    // SAFETY: out uniquely owns size initialized bytes.
    let output = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), size) };
    let result = if decode {
        with_context(&DECODER, |ctx| ctx.decompress(output, input))
    } else {
        let level = if count == 0 {
            3
        } else {
            // SAFETY: HDF5 supplied at least one filter parameter.
            unsafe { *params }.cast_signed()
        };
        with_context(&ENCODER, |ctx| ctx.compress(output, input, level))
    };
    // SAFETY: release only the discarded allocation. HDF5 owns the surviving one.
    unsafe {
        if let Some(written) = result
            && written > 0
        {
            H5free_memory(ptr);
            *buffer = out;
            *capacity = size;
            written
        } else {
            H5free_memory(out);
            0
        }
    }
}
