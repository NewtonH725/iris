use crate::core::types::RgbHistogram;

const TARGET_SAMPLE_PIXELS: usize = 150_000;

/// Computes an adaptive 256-bin RGB + Luma (Rec.709) histogram from RGBA8 pixels.
/// Samples at most ~150k pixels uniformly across the buffer so it completes in < 1 ms.
pub fn compute_histogram(rgba: &[u8]) -> RgbHistogram {
    let mut hist = RgbHistogram::default();
    let total_pixels = rgba.len() / 4;
    if total_pixels == 0 {
        return hist;
    }

    let step = (total_pixels / TARGET_SAMPLE_PIXELS).max(1);
    let byte_step = step * 4;

    let mut idx = 0usize;
    while idx + 3 < rgba.len() {
        let r = rgba[idx];
        let g = rgba[idx + 1];
        let b = rgba[idx + 2];

        // Rec.709 integer approximation (54 + 183 + 19 = 256):
        let luma =
            (((r as u32) * 54 + (g as u32) * 183 + (b as u32) * 19 + 128) >> 8).min(255) as usize;

        hist.r[r as usize] += 1;
        hist.g[g as usize] += 1;
        hist.b[b as usize] += 1;
        hist.luma[luma] += 1;

        idx += byte_step;
    }

    hist
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_histogram_counts_and_normalization() {
        // 4 primary/white pixels + 4 mid-gray pixels so interior peak is 4
        let rgba = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            255, 255, 255, 255, // white
            128, 128, 128, 255, // gray
            128, 128, 128, 255, // gray
            128, 128, 128, 255, // gray
            128, 128, 128, 255, // gray
        ];

        let hist = compute_histogram(&rgba);
        assert_eq!(hist.r[255], 2);
        assert_eq!(hist.r[0], 2);
        assert_eq!(hist.r[128], 4);
        assert_eq!(hist.g[255], 2);
        assert_eq!(hist.b[255], 2);
        assert_eq!(hist.luma[255], 1);

        let norm = hist.normalized();
        assert!((norm.r[128] - 1.0).abs() < 1e-5);
        assert!((norm.r[255] - 0.5).abs() < 1e-5);
        assert!((norm.luma[255] - 0.25).abs() < 1e-5);
    }

    #[test]
    fn test_histogram_adaptive_sampling_large_buffer() {
        // 4000 x 3000 = 12M pixels
        let rgba = vec![128u8; 4000 * 3000 * 4];
        let hist = compute_histogram(&rgba);
        let total_samples: u32 = hist.r.iter().sum();
        assert!(total_samples > 100_000 && total_samples <= 200_000);
        assert_eq!(hist.r[128], total_samples);
    }
}
