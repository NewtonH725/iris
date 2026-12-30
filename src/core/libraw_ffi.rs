#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

#[cfg(not(target_os = "windows"))]
use std::ffi::CString;
use std::marker::PhantomData;
use std::os::raw::c_int;
#[cfg(target_os = "windows")]
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;

use crate::core::types::{IrisError, IrisResult};

#[allow(dead_code)]
mod bindings {
    include!(concat!(env!("OUT_DIR"), "/libraw_bindings.rs"));
}

#[cfg(not(target_os = "windows"))]
use bindings::libraw_open_file;
#[cfg(target_os = "windows")]
use bindings::libraw_open_wfile;
use bindings::{
    libraw_close, libraw_data_t, libraw_dcraw_clear_mem, libraw_dcraw_make_mem_image,
    libraw_dcraw_make_mem_thumb, libraw_dcraw_process, libraw_init, libraw_processed_image_t,
    libraw_unpack, libraw_unpack_thumb, LibRaw_image_formats,
};

const MIN_THUMB_LONG_EDGE: u32 = 800;
/// Upper bound on RAW file size accepted by `libraw_r` to prevent resource exhaustion.
const MAX_RAW_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Output of `libraw_r` preview extraction or demosaic fallback.
#[derive(Debug)]
pub enum LibRawImageOutput {
    /// Embedded JPEG bytes ready for `zune-jpeg`.
    Jpeg(Vec<u8>),
    /// Uncompressed 8-bit RGB interleaved buffer `(width, height, rgb_bytes)`.
    Rgb8 {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
}

/// RAII wrapper around `libraw_data_t*`.
/// Intentionally `!Send` and `!Sync` via `PhantomData<*mut ()>` so it cannot be shared across threads.
pub struct LibRawHandle {
    ptr: NonNull<libraw_data_t>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl LibRawHandle {
    /// Initializes a new thread-local `libraw_r` handle.
    pub fn new() -> IrisResult<Self> {
        let raw = unsafe { libraw_init(0) };
        let ptr = NonNull::new(raw).ok_or_else(|| IrisError::LibRaw {
            code: -1,
            message: "libraw_init returned null".to_string(),
        })?;
        Ok(Self {
            ptr,
            _not_send_sync: PhantomData,
        })
    }

    /// Opens a RAW file from disk using wide UTF-16 paths on Windows (`libraw_open_wfile`)
    /// and UTF-8 C strings on Unix (`libraw_open_file`).
    #[cfg(target_os = "windows")]
    pub fn open_file(&mut self, path: &Path) -> IrisResult<()> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        if wide.len() <= 1 || wide[..wide.len() - 1].contains(&0) {
            return Err(IrisError::InvalidPath(path.display().to_string()));
        }

        let rc = unsafe { libraw_open_wfile(self.ptr.as_ptr(), wide.as_ptr()) };
        check_rc(rc, "libraw_open_wfile")
    }

    /// Opens a RAW file from disk.
    #[cfg(not(target_os = "windows"))]
    pub fn open_file(&mut self, path: &Path) -> IrisResult<()> {
        let path_str = path
            .to_str()
            .ok_or_else(|| IrisError::InvalidPath(path.display().to_string()))?;
        let c_path = CString::new(path_str)
            .map_err(|_| IrisError::InvalidPath(path.display().to_string()))?;

        let rc = unsafe { libraw_open_file(self.ptr.as_ptr(), c_path.as_ptr()) };
        check_rc(rc, "libraw_open_file")
    }

    /// Unpacks the embedded thumbnail.
    pub fn unpack_thumb(&mut self) -> IrisResult<()> {
        let rc = unsafe { libraw_unpack_thumb(self.ptr.as_ptr()) };
        check_rc(rc, "libraw_unpack_thumb")
    }

    /// Creates an in-memory copy of the unpacked thumbnail.
    pub fn make_mem_thumb(&mut self) -> IrisResult<LibRawProcessedMem> {
        let mut errc: c_int = 0;
        let ptr = unsafe { libraw_dcraw_make_mem_thumb(self.ptr.as_ptr(), &mut errc) };
        check_rc(errc, "libraw_dcraw_make_mem_thumb")?;
        let nn = NonNull::new(ptr).ok_or_else(|| IrisError::LibRaw {
            code: errc,
            message: "libraw_dcraw_make_mem_thumb returned null".to_string(),
        })?;
        Ok(LibRawProcessedMem { ptr: nn })
    }

    /// Unpacks RAW sensor data.
    pub fn unpack(&mut self) -> IrisResult<()> {
        let rc = unsafe { libraw_unpack(self.ptr.as_ptr()) };
        check_rc(rc, "libraw_unpack")
    }

    /// Runs dcraw processing with fast half-size demosaic, camera WB, and 8-bit output.
    pub fn process_half_size_camera_wb(&mut self) -> IrisResult<()> {
        unsafe {
            let data = self.ptr.as_mut();
            data.params.half_size = 1;
            data.params.use_camera_wb = 1;
            data.params.output_bps = 8;
        }
        let rc = unsafe { libraw_dcraw_process(self.ptr.as_ptr()) };
        check_rc(rc, "libraw_dcraw_process")
    }

    /// Creates an in-memory processed RGB image.
    pub fn make_mem_image(&mut self) -> IrisResult<LibRawProcessedMem> {
        let mut errc: c_int = 0;
        let ptr = unsafe { libraw_dcraw_make_mem_image(self.ptr.as_ptr(), &mut errc) };
        check_rc(errc, "libraw_dcraw_make_mem_image")?;
        let nn = NonNull::new(ptr).ok_or_else(|| IrisError::LibRaw {
            code: errc,
            message: "libraw_dcraw_make_mem_image returned null".to_string(),
        })?;
        Ok(LibRawProcessedMem { ptr: nn })
    }
}

impl Drop for LibRawHandle {
    fn drop(&mut self) {
        unsafe {
            libraw_close(self.ptr.as_ptr());
        }
    }
}

/// RAII wrapper around `libraw_processed_image_t*`.
pub struct LibRawProcessedMem {
    ptr: NonNull<libraw_processed_image_t>,
}

impl LibRawProcessedMem {
    pub fn format(&self) -> LibRaw_image_formats {
        unsafe { self.ptr.as_ref().type_ }
    }

    pub fn width(&self) -> u32 {
        unsafe { self.ptr.as_ref().width as u32 }
    }

    pub fn height(&self) -> u32 {
        unsafe { self.ptr.as_ref().height as u32 }
    }

    pub fn colors(&self) -> u16 {
        unsafe { self.ptr.as_ref().colors }
    }

    pub fn bits(&self) -> u16 {
        unsafe { self.ptr.as_ref().bits }
    }

    pub fn data(&self) -> &[u8] {
        unsafe {
            let img = self.ptr.as_ref();
            let raw_len = img.data_size as usize;
            if raw_len == 0 || raw_len > isize::MAX as usize {
                return &[];
            }
            std::slice::from_raw_parts(img.data.as_ptr(), raw_len)
        }
    }
}

impl Drop for LibRawProcessedMem {
    fn drop(&mut self) {
        unsafe {
            libraw_dcraw_clear_mem(self.ptr.as_ptr());
        }
    }
}

fn check_rc(rc: c_int, op: &str) -> IrisResult<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(IrisError::LibRaw {
            code: rc,
            message: format!("{op} failed with code {rc}"),
        })
    }
}

/// Extracts the embedded JPEG preview if its long edge is `>= 800 px`;
/// otherwise performs a fast half-size demosaic with camera white balance.
///
/// On Linux (outside unit tests and nested workers), delegates decoding to an isolated
/// `--libraw-worker` subprocess confined with Landlock LSM (read-only on `path`) + seccomp-bpf.
pub fn extract_preview_or_fallback(path: &Path) -> IrisResult<LibRawImageOutput> {
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(IrisError::Decode(format!(
            "Empty RAW file (0 bytes): {}",
            path.display()
        )));
    }
    if meta.len() > MAX_RAW_FILE_BYTES {
        return Err(IrisError::Decode(format!(
            "RAW file exceeds max supported size ({} bytes): {}",
            meta.len(),
            path.display()
        )));
    }

    #[cfg(all(target_os = "linux", not(test)))]
    {
        if !crate::core::sandbox::is_sandbox_disabled_or_nested() {
            return crate::core::sandbox::extract_preview_via_sandboxed_worker(path);
        }
    }

    extract_preview_or_fallback_in_process(path)
}

/// In-process `libraw_r` preview extraction / half-size demosaic fallback.
/// Invoked directly inside the sandboxed worker subprocess on Linux, or in-process on Windows/tests.
pub fn extract_preview_or_fallback_in_process(path: &Path) -> IrisResult<LibRawImageOutput> {
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(IrisError::Decode(format!(
            "Empty RAW file (0 bytes): {}",
            path.display()
        )));
    }
    if meta.len() > MAX_RAW_FILE_BYTES {
        return Err(IrisError::Decode(format!(
            "RAW file exceeds max supported size ({} bytes): {}",
            meta.len(),
            path.display()
        )));
    }

    let mut handle = LibRawHandle::new()?;
    handle.open_file(path)?;

    if handle.unpack_thumb().is_ok() {
        if let Ok(thumb) = handle.make_mem_thumb() {
            if thumb.format() == LibRaw_image_formats::LIBRAW_IMAGE_JPEG {
                let bytes = thumb.data().to_vec();
                if bytes.len() >= 4 {
                    if let Some((w, h)) = probe_jpeg_dimensions(&bytes) {
                        if w > 0 && h > 0 && w.max(h) >= MIN_THUMB_LONG_EDGE {
                            return Ok(LibRawImageOutput::Jpeg(bytes));
                        }
                    }
                }
            }
        }
    }

    // Fallback: half-size demosaic with camera WB and 8-bit output
    handle.unpack()?;
    handle.process_half_size_camera_wb()?;
    let mem_img = handle.make_mem_image()?;
    let w = mem_img.width();
    let h = mem_img.height();
    let expected_rgb_len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| IrisError::LibRaw {
            code: -3,
            message: format!("Processed dimensions overflow: {w}x{h}"),
        })?;
    if mem_img.format() != LibRaw_image_formats::LIBRAW_IMAGE_BITMAP
        || mem_img.colors() != 3
        || mem_img.bits() != 8
        || w == 0
        || h == 0
        || mem_img.data().len() < expected_rgb_len
    {
        return Err(IrisError::LibRaw {
            code: -2,
            message: format!(
                "Unexpected processed image format: {w}x{h}, colors={}, bits={}, bytes={}",
                mem_img.colors(),
                mem_img.bits(),
                mem_img.data().len()
            ),
        });
    }

    Ok(LibRawImageOutput::Rgb8 {
        width: w,
        height: h,
        data: mem_img.data()[..expected_rgb_len].to_vec(),
    })
}

/// Probes JPEG dimensions via `zune-jpeg` header parsing without full pixel decode.
fn probe_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut decoder = zune_jpeg::JpegDecoder::new(bytes);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    Some((info.width as u32, info.height as u32))
}
