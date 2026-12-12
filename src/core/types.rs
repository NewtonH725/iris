use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;

/// Unified error type for the Iris core engine.
#[derive(Debug, Error)]
pub enum IrisError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Invalid path or missing parent directory: {0}")]
    InvalidPath(String),

    #[error("Unsupported or missing image file for asset: {0}")]
    UnsupportedAsset(String),

    #[error("RAF fast-path error: {0}")]
    RafFastPath(String),

    #[error("TIFF fast-path error: {0}")]
    TiffFastPath(String),

    #[error("LibRaw error (code {code}): {message}")]
    LibRaw { code: i32, message: String },

    #[error("Image decode error: {0}")]
    Decode(String),

    #[error("Image resize error: {0}")]
    Resize(String),

    #[error("Network/Updater error: {0}")]
    Updater(String),

    #[error("Checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("XMP sidecar error: {0}")]
    Xmp(String),

    #[error("Culling/Trash operation error: {0}")]
    Culling(String),

    #[error("Operation cancelled")]
    Cancelled,
}

pub type IrisResult<T> = Result<T, IrisError>;

/// Culling pick flag compatible with Lightroom / digiKam (`digiKam:PickLabel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PickFlag {
    #[default]
    None = 0,
    Rejected = 1,
    Picked = 3,
}

impl PickFlag {
    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::Rejected,
            3 => Self::Picked,
            _ => Self::None,
        }
    }

    pub fn as_digikam_label(self) -> u8 {
        self as u8
    }
}

/// Non-destructive culling metadata stored in `.xmp` sidecars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CullingMetadata {
    /// Star rating (`0..=5`).
    pub rating: u8,
    /// Pick / Reject flag.
    pub pick: PickFlag,
}

/// Target backup synchronization state for an asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum TargetSyncState {
    #[default]
    NotCopied = 0,
    Queued = 1,
    Copying = 2,
    Copied = 3,
    Error = 4,
}

impl TargetSyncState {
    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::Queued,
            2 => Self::Copying,
            3 => Self::Copied,
            4 => Self::Error,
            _ => Self::NotCopied,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Verified file reference stored in the Target folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFileRef {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// Per-asset synchronization status against the configured Target folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TargetAssetStatus {
    pub state: TargetSyncState,
    pub target_refs: Vec<TargetFileRef>,
    pub error_message: Option<String>,
}

impl TargetAssetStatus {
    pub fn is_backed_up(&self) -> bool {
        self.state == TargetSyncState::Copied
    }

    pub fn is_pending(&self) -> bool {
        matches!(
            self.state,
            TargetSyncState::Queued | TargetSyncState::Copying
        )
    }
}

/// Classification of a grouped photographic asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    RawOnly,
    JpgOnly,
    RawPlusJpg,
}

/// Represents a single logical photo (possibly pairing RAW + JPG + XMP sidecar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoAsset {
    pub id: usize,
    pub stem: String,
    pub raw_path: Option<PathBuf>,
    pub jpg_path: Option<PathBuf>,
    pub xmp_path: Option<PathBuf>,
    pub kind: AssetKind,
    pub file_size_bytes: u64,
    pub modified_ts: i64,
    pub culling: CullingMetadata,
}

impl PhotoAsset {
    /// Returns the preferred path for EXIF/metadata inspection.
    pub fn primary_path(&self) -> Option<&PathBuf> {
        self.raw_path.as_ref().or(self.jpg_path.as_ref())
    }

    /// Returns all existing associated files for synchronized culling (`RAW`, `JPG`, `XMP`).
    pub fn all_associated_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(3);
        if let Some(ref p) = self.raw_path {
            if p.exists() {
                paths.push(p.clone());
            }
        }
        if let Some(ref p) = self.jpg_path {
            if p.exists() {
                paths.push(p.clone());
            }
        }
        if let Some(ref p) = self.xmp_path {
            if p.exists() {
                paths.push(p.clone());
            }
        } else if let Some(fallback_xmp) = self
            .primary_path()
            .and_then(|p| p.parent())
            .map(|dir| dir.join(format!("{}.xmp", self.stem)))
        {
            if fallback_xmp.exists() {
                paths.push(fallback_xmp);
            }
        }
        paths
    }
}

/// Extracted EXIF and color profile metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ExifInfo {
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub focal_length_mm: Option<f32>,
    pub focal_length_35mm: Option<u16>,
    pub shutter_speed: Option<String>,
    pub aperture: Option<f32>,
    pub iso: Option<u32>,
    pub color_profile: String,
    pub orientation: u16,
    pub date_taken: Option<String>,
}

impl Default for ExifInfo {
    fn default() -> Self {
        Self {
            camera_model: None,
            lens_model: None,
            focal_length_mm: None,
            focal_length_35mm: None,
            shutter_speed: None,
            aperture: None,
            iso: None,
            color_profile: "sRGB".to_string(),
            orientation: 1,
            date_taken: None,
        }
    }
}

/// Normalized histogram bins in `[0.0, 1.0]` for UI rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedHistogram {
    pub r: [f32; 256],
    pub g: [f32; 256],
    pub b: [f32; 256],
    pub luma: [f32; 256],
}

/// 256-bin RGB and luminance histogram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbHistogram {
    pub r: [u32; 256],
    pub g: [u32; 256],
    pub b: [u32; 256],
    pub luma: [u32; 256],
}

impl Default for RgbHistogram {
    fn default() -> Self {
        Self {
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            luma: [0; 256],
        }
    }
}

impl RgbHistogram {
    /// Normalizes all channels to `[0.0, 1.0]` relative to the maximum peak
    /// across R, G, B, and Luma (excluding extreme 0/255 clipping spikes if interior peaks exist,
    /// falling back to global max).
    pub fn normalized(&self) -> NormalizedHistogram {
        let max_interior = (1..255)
            .flat_map(|i| [self.r[i], self.g[i], self.b[i], self.luma[i]])
            .max()
            .unwrap_or(0);

        let global_max = self
            .r
            .iter()
            .chain(self.g.iter())
            .chain(self.b.iter())
            .chain(self.luma.iter())
            .copied()
            .max()
            .unwrap_or(0);

        let scale = if max_interior > 0 {
            max_interior as f32
        } else if global_max > 0 {
            global_max as f32
        } else {
            1.0
        };

        let mut out = NormalizedHistogram {
            r: [0.0; 256],
            g: [0.0; 256],
            b: [0.0; 256],
            luma: [0.0; 256],
        };

        for i in 0..256 {
            out.r[i] = (self.r[i] as f32 / scale).min(1.0);
            out.g[i] = (self.g[i] as f32 / scale).min(1.0);
            out.b[i] = (self.b[i] as f32 / scale).min(1.0);
            out.luma[i] = (self.luma[i] as f32 / scale).min(1.0);
        }

        out
    }
}

/// Requested preview resolution tier for RAW fast-path extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewTier {
    Thumbnail,
    Full,
}

/// Cached byte-offset index for embedded JPEG previews inside a RAW container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawPreviewIndex {
    pub small: Option<(u64, u32)>,
    pub full: Option<(u64, u32)>,
    pub orientation: u16,
    pub source_label: &'static str,
}

/// Decoded RGBA8 image ready for display or caching.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba_bytes: Arc<Vec<u8>>,
    pub exif: ExifInfo,
    pub histogram: RgbHistogram,
    pub source_label: String,
    pub is_extended_metadata_ready: bool,
}

impl DecodedImage {
    /// Approximate memory footprint in bytes for cache budgeting.
    pub fn byte_size(&self) -> usize {
        self.rgba_bytes.len()
    }
}
