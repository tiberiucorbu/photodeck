use std::path::Path;
use std::process::Command;

use image::{Rgba, RgbaImage};
use photodeck_core::pipeline::encode_jpeg;

/// Extract a video thumbnail JPEG using `ffmpeg` if available on PATH,
/// with a clean generated placeholder fallback when `ffmpeg` is absent.
pub fn extract_video_thumb_jpeg(path: &Path, max_dim: u32) -> Result<Vec<u8>, String> {
    let dim = max_dim.clamp(64, 1280);
    // Try seeking to 1.0s first (skips black intro frames), then 0.0s for short clips.
    for seek in ["00:00:01", "00:00:00"] {
        let scale_filter = format!("scale='min({dim},iw)':-2");
        let output = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                seek,
                "-i",
            ])
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                &scale_filter,
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "-q:v",
                "4",
                "-",
            ])
            .output();

        if let Ok(out) = output {
            if out.status.success() && out.stdout.len() > 256 && out.stdout.starts_with(&[0xFF, 0xD8]) {
                return Ok(out.stdout);
            }
        }
    }

    // Fallback placeholder with a centered play triangle so videos still display cleanly without ffmpeg.
    let w = dim.min(360);
    let h = (w * 3) / 4;
    let mut img = RgbaImage::from_pixel(w, h, Rgba([28, 34, 42, 255]));
    let cx = w as i32 / 2;
    let cy = h as i32 / 2;
    let r = (h as i32 / 5).max(16);
    for y in (cy - r)..=(cy + r) {
        let dy = (y - cy).abs();
        let half_w = (r - dy) * 2;
        for x in (cx - r / 2)..=(cx - r / 2 + half_w) {
            if x >= 0 && x < w as i32 && y >= 0 && y < h as i32 {
                img.put_pixel(x as u32, y as u32, Rgba([230, 236, 244, 255]));
            }
        }
    }
    encode_jpeg(&img, 80).map_err(|e| e.to_string())
}

/// Capture a full-resolution JPEG snapshot from a video at `time_sec` into `dest_path`.
pub fn capture_video_snapshot(
    video_path: &Path,
    time_sec: f32,
    dest_path: &Path,
) -> Result<(), String> {
    let ts = format!("{:.3}", time_sec.max(0.0));
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-ss",
            &ts,
            "-i",
        ])
        .arg(video_path)
        .args(["-frames:v", "1", "-q:v", "2"])
        .arg(dest_path)
        .output()
        .map_err(|e| format!("failed to run ffmpeg (is ffmpeg installed?): {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg snapshot failed: {}", stderr.trim()));
    }
    Ok(())
}
