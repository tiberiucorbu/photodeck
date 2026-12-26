use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use parking_lot::Mutex;

const MAX_FPS: f64 = 30.0;
const MAX_VIDEO_LONG_EDGE: u32 = 960;

struct FramePacket {
    pts_sec: f64,
    image: ColorImage,
}

#[derive(Debug, Clone)]
pub struct VideoMeta {
    /// Post-rotation display width (already swapped for 90°/270° phone videos).
    pub width: u32,
    /// Post-rotation display height.
    pub height: u32,
    pub duration_sec: f64,
    pub fps: f64,
}

/// Inline native GPU video player backed by `ffmpeg` raw RGBA frame pipe + synchronized `ffplay` audio.
/// - Handles portrait/vertical smartphone rotation metadata (zero skew)
/// - Uses wall-clock pacing with automatic late-frame dropping (zero slow-motion drift)
/// - Starts audio on Frame 0 arrival so A/V stays tightly synced
/// - Cleanly kills child processes on pause, seek, switch, or drop.
pub struct InlineVideoPlayer {
    pub current_id: Option<String>,
    pub source: String,
    pub meta: Option<VideoMeta>,
    pub playing: bool,
    pub muted: bool,
    pub position_sec: f64,
    pub error: Option<String>,
    pub texture: Option<TextureHandle>,

    stop_flag: Arc<AtomicBool>,
    finished_flag: Arc<AtomicBool>,
    latest_frame: Arc<Mutex<Option<FramePacket>>>,
    audio_child: Arc<Mutex<Option<Child>>>,
    video_child: Arc<Mutex<Option<Child>>>,
}

impl InlineVideoPlayer {
    pub fn new() -> Self {
        Self {
            current_id: None,
            source: String::new(),
            meta: None,
            playing: false,
            muted: false,
            position_sec: 0.0,
            error: None,
            texture: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            finished_flag: Arc::new(AtomicBool::new(false)),
            latest_frame: Arc::new(Mutex::new(None)),
            audio_child: Arc::new(Mutex::new(None)),
            video_child: Arc::new(Mutex::new(None)),
        }
    }

    pub fn open(&mut self, photo_id: &str, source: String, ctx: &egui::Context) {
        if self.current_id.as_deref() == Some(photo_id) && self.source == source {
            return;
        }
        self.stop();
        self.current_id = Some(photo_id.to_string());
        self.source = source.clone();
        self.position_sec = 0.0;
        self.error = None;
        self.texture = None;

        match probe_video(&source) {
            Ok(meta) => {
                self.meta = Some(meta);
                self.start_pipeline(0.0, ctx);
            }
            Err(e) => {
                self.meta = None;
                self.error = Some(e);
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.playing = false;
        self.kill_children();
        *self.latest_frame.lock() = None;
    }

    pub fn clear(&mut self) {
        self.stop();
        self.current_id = None;
        self.source.clear();
        self.meta = None;
        self.texture = None;
        self.error = None;
        self.position_sec = 0.0;
    }

    pub fn toggle_play(&mut self, ctx: &egui::Context) {
        if self.meta.is_none() {
            return;
        }
        if self.playing {
            self.stop();
        } else {
            let mut start = self.position_sec;
            if let Some(m) = &self.meta {
                if m.duration_sec > 0.2 && start >= m.duration_sec - 0.15 {
                    start = 0.0;
                }
            }
            self.start_pipeline(start, ctx);
        }
    }

    pub fn seek(&mut self, sec: f64, ctx: &egui::Context) {
        let clamped = if let Some(m) = &self.meta {
            sec.clamp(0.0, m.duration_sec.max(0.0))
        } else {
            sec.max(0.0)
        };
        let was_playing = self.playing;
        self.stop();
        self.position_sec = clamped;
        if was_playing {
            self.start_pipeline(clamped, ctx);
        } else {
            self.start_single_frame(clamped, ctx);
        }
    }

    pub fn toggle_mute(&mut self, ctx: &egui::Context) {
        self.muted = !self.muted;
        if self.playing {
            let pos = self.position_sec;
            self.stop();
            self.start_pipeline(pos, ctx);
        }
    }

    fn kill_children(&self) {
        if let Some(mut child) = self.audio_child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut child) = self.video_child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn start_single_frame(&mut self, start_sec: f64, ctx: &egui::Context) {
        let Some(meta) = self.meta.clone() else {
            return;
        };
        let (out_w, out_h) = scaled_dims(meta.width, meta.height);
        let source = self.source.clone();
        let latest = self.latest_frame.clone();
        let ctx = ctx.clone();

        std::thread::Builder::new()
            .name("photodeck-vid-frame".into())
            .spawn(move || {
                let output = Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-ss",
                        &format!("{start_sec:.3}"),
                        "-i",
                        &source,
                        "-frames:v",
                        "1",
                        "-vf",
                        &format!("scale={out_w}:{out_h}:flags=fast_bilinear"),
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "rgba",
                        "-",
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output();

                if let Ok(out) = output {
                    let expected = (out_w as usize) * (out_h as usize) * 4;
                    if out.stdout.len() >= expected {
                        let image = ColorImage::from_rgba_unmultiplied(
                            [out_w as usize, out_h as usize],
                            &out.stdout[..expected],
                        );
                        *latest.lock() = Some(FramePacket {
                            pts_sec: start_sec,
                            image,
                        });
                        ctx.request_repaint();
                    }
                }
            })
            .ok();
    }

    fn start_pipeline(&mut self, start_sec: f64, ctx: &egui::Context) {
        let Some(meta) = self.meta.clone() else {
            return;
        };
        let (out_w, out_h) = scaled_dims(meta.width, meta.height);
        let play_fps = meta.fps.clamp(12.0, MAX_FPS);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let finished_flag = Arc::new(AtomicBool::new(false));
        self.stop_flag = stop_flag.clone();
        self.finished_flag = finished_flag.clone();
        self.playing = true;
        self.position_sec = start_sec;
        self.error = None;
        *self.latest_frame.lock() = None;

        // Input-seek (-ss before -i) + multi-threaded decode + fast bilinear resize matching
        // post-autorotate portrait/landscape dimensions.
        let child_res = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "0",
                "-ss",
                &format!("{start_sec:.3}"),
                "-i",
                &self.source,
                "-an",
                "-sn",
                "-vf",
                &format!("fps={play_fps:.3},scale={out_w}:{out_h}:flags=fast_bilinear"),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();

        let mut child = match child_res {
            Ok(c) => c,
            Err(e) => {
                self.playing = false;
                self.error = Some(format!("ffmpeg unavailable: {e}"));
                return;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            self.playing = false;
            let _ = child.kill();
            self.error = Some("failed to capture ffmpeg stdout".into());
            return;
        };

        *self.video_child.lock() = Some(child);

        let video_child_slot = self.video_child.clone();
        let audio_child_slot = self.audio_child.clone();
        let latest_slot = self.latest_frame.clone();
        let source_for_audio = self.source.clone();
        let muted = self.muted;
        let ctx = ctx.clone();

        std::thread::Builder::new()
            .name("photodeck-vid-play".into())
            .spawn(move || {
                let frame_bytes = (out_w as usize) * (out_h as usize) * 4;
                let mut buf = vec![0u8; frame_bytes];
                let frame_dur = Duration::from_secs_f64(1.0 / play_fps);

                // Decode Frame 0 FIRST before starting audio so A/V clocks align tightly!
                if stop_flag.load(Ordering::Relaxed) || stdout.read_exact(&mut buf).is_err() {
                    finished_flag.store(true, Ordering::SeqCst);
                    if let Some(mut c) = video_child_slot.lock().take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    ctx.request_repaint();
                    return;
                }

                // Start synchronized ffplay audio right as Frame 0 becomes ready
                if !muted && !stop_flag.load(Ordering::Relaxed) {
                    if let Ok(audio) = Command::new("ffplay")
                        .args([
                            "-nodisp",
                            "-autoexit",
                            "-loglevel",
                            "quiet",
                            "-ss",
                            &format!("{start_sec:.3}"),
                            &source_for_audio,
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                    {
                        *audio_child_slot.lock() = Some(audio);
                    }
                }

                // Compensate slightly for ffplay PipeWire/PulseAudio stream open latency when unmuted
                let t0 = if !muted {
                    Instant::now() + Duration::from_millis(120)
                } else {
                    Instant::now()
                };
                *latest_slot.lock() = Some(FramePacket {
                    pts_sec: start_sec,
                    image: ColorImage::from_rgba_unmultiplied(
                        [out_w as usize, out_h as usize],
                        &buf,
                    ),
                });
                ctx.request_repaint();

                let mut frame_idx: u64 = 1;
                while !stop_flag.load(Ordering::Relaxed) {
                    if stdout.read_exact(&mut buf).is_err() {
                        break;
                    }
                    let target_t = t0 + frame_dur.mul_f64(frame_idx as f64);
                    let now = Instant::now();

                    // Drop stale late frames instead of slipping into slow motion!
                    if now > target_t + frame_dur {
                        frame_idx += 1;
                        continue;
                    }

                    // Sleep cleanly until frame presentation time (interruptible on stop)
                    if target_t > now {
                        let mut remaining = target_t - now;
                        while remaining > Duration::from_millis(8) {
                            if stop_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(8));
                            let cur = Instant::now();
                            if cur >= target_t {
                                remaining = Duration::ZERO;
                                break;
                            }
                            remaining = target_t - cur;
                        }
                        if !stop_flag.load(Ordering::Relaxed) && remaining > Duration::ZERO {
                            std::thread::sleep(remaining);
                        }
                    }

                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }

                    let pts_sec = start_sec + (frame_idx as f64 / play_fps);
                    let image = ColorImage::from_rgba_unmultiplied(
                        [out_w as usize, out_h as usize],
                        &buf,
                    );
                    *latest_slot.lock() = Some(FramePacket { pts_sec, image });
                    ctx.request_repaint();
                    frame_idx += 1;
                }

                finished_flag.store(true, Ordering::SeqCst);
                if let Some(mut c) = video_child_slot.lock().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                if let Some(mut a) = audio_child_slot.lock().take() {
                    let _ = a.kill();
                    let _ = a.wait();
                }
                ctx.request_repaint();
            })
            .ok();
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(pkt) = self.latest_frame.lock().take() {
            self.position_sec = pkt.pts_sec;
            if let Some(tex) = &mut self.texture {
                // Re-allocate if dimensions changed (e.g., switching portrait/landscape videos)
                if tex.size() == pkt.image.size {
                    tex.set(pkt.image, TextureOptions::LINEAR);
                } else {
                    self.texture = Some(ctx.load_texture(
                        "inline-video-frame",
                        pkt.image,
                        TextureOptions::LINEAR,
                    ));
                }
            } else {
                self.texture = Some(ctx.load_texture(
                    "inline-video-frame",
                    pkt.image,
                    TextureOptions::LINEAR,
                ));
            }
        }
        if self.playing && self.finished_flag.load(Ordering::SeqCst) {
            self.playing = false;
            self.kill_children();
        }
        if self.playing {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
}

impl Drop for InlineVideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Scale both landscape and portrait videos so the long edge fits within `MAX_VIDEO_LONG_EDGE`,
/// preserving exact aspect ratio and rounding to even pixel dimensions for `ffmpeg`.
fn scaled_dims(w: u32, h: u32) -> (u32, u32) {
    let w = w.max(16);
    let h = h.max(16);
    let long_edge = w.max(h);
    if long_edge <= MAX_VIDEO_LONG_EDGE {
        return (((w / 2).max(8)) * 2, ((h / 2).max(8)) * 2);
    }
    let scale = MAX_VIDEO_LONG_EDGE as f32 / long_edge as f32;
    let nw = ((w as f32 * scale).round() as u32 / 2).max(8) * 2;
    let nh = ((h as f32 * scale).round() as u32 / 2).max(8) * 2;
    (nw, nh)
}

fn parse_ratio(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if let Some((a, b)) = s.split_once('/').or_else(|| s.split_once(':')) {
        let num: f64 = a.parse().ok()?;
        let den: f64 = b.parse().ok()?;
        if den > 0.0 && num > 0.0 {
            return Some(num / den);
        }
    } else if let Ok(v) = s.parse::<f64>() {
        if v > 0.0 {
            return Some(v);
        }
    }
    None
}

fn extract_rotation_deg(stream: &serde_json::Value) -> i32 {
    // Modern FFmpeg (6/7+): Display Matrix in side_data_list[].rotation
    if let Some(list) = stream.get("side_data_list").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(rot) = item.get("rotation") {
                if let Some(i) = rot.as_i64() {
                    return i as i32;
                }
                if let Some(f) = rot.as_f64() {
                    return f.round() as i32;
                }
                if let Some(s) = rot.as_str() {
                    if let Ok(f) = s.trim().parse::<f64>() {
                        return f.round() as i32;
                    }
                }
            }
        }
    }
    // Older containers: tags.rotate
    if let Some(rot) = stream
        .get("tags")
        .and_then(|t| t.get("rotate"))
        .and_then(|v| v.as_str())
    {
        if let Ok(f) = rot.trim().parse::<f64>() {
            return f.round() as i32;
        }
    }
    0
}

pub fn probe_video(source: &str) -> Result<VideoMeta, String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
            source,
        ])
        .output()
        .map_err(|e| format!("ffprobe unavailable: {e}"))?;

    if !out.status.success() {
        return Err("ffprobe could not read video stream".into());
    }
    let val: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid ffprobe output: {e}"))?;
    let stream = val
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| "no video stream found".to_string())?;

    let mut width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(640) as u32;
    let mut height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(360) as u32;

    // Apply non-square pixel sample aspect ratio (e.g. anamorphic clips)
    if let Some(sar_str) = stream.get("sample_aspect_ratio").and_then(|v| v.as_str()) {
        if let Some(sar) = parse_ratio(sar_str) {
            if (sar - 1.0).abs() > 0.02 {
                width = ((width as f64) * sar).round().max(16.0) as u32;
            }
        }
    }

    // Swap width/height for 90° / 270° rotated smartphone portrait videos
    // because ffmpeg auto-rotates decoded frames by default.
    let rot = extract_rotation_deg(stream);
    if rot.rem_euclid(180) == 90 {
        std::mem::swap(&mut width, &mut height);
    }

    let duration_sec = val
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| {
            stream
                .get("duration")
                .and_then(|d| d.as_str())
                .and_then(|s| s.parse::<f64>().ok())
        })
        .unwrap_or(0.0);

    let fps = stream
        .get("avg_frame_rate")
        .and_then(|v| v.as_str())
        .and_then(parse_ratio)
        .filter(|&f| f >= 5.0 && f <= 240.0)
        .or_else(|| {
            stream
                .get("r_frame_rate")
                .and_then(|v| v.as_str())
                .and_then(parse_ratio)
                .filter(|&f| f >= 5.0 && f <= 240.0)
        })
        .unwrap_or(30.0);

    Ok(VideoMeta {
        width,
        height,
        duration_sec,
        fps,
    })
}

pub fn format_timecode(sec: f64) -> String {
    let total = sec.max(0.0).round() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_swaps_vertical_dimensions_and_scales_long_edge() {
        let stream = serde_json::json!({
            "width": 1920,
            "height": 1080,
            "side_data_list": [{ "rotation": -90 }]
        });
        assert_eq!(extract_rotation_deg(&stream), -90);
        assert_eq!((-90i32).rem_euclid(180), 90);
        // Portrait 1080x1920 scaled to long edge 960 -> 540x960
        assert_eq!(scaled_dims(1080, 1920), (540, 960));
        // Landscape 1920x1080 scaled to long edge 960 -> 960x540
        assert_eq!(scaled_dims(1920, 1080), (960, 540));
    }
}
