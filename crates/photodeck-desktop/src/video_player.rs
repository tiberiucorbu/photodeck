use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

const TARGET_FPS: f64 = 30.0;
const MAX_VIDEO_WIDTH: u32 = 1280;

struct FramePacket {
    pts_sec: f64,
    image: ColorImage,
}

#[derive(Debug, Clone)]
pub struct VideoMeta {
    pub width: u32,
    pub height: u32,
    pub duration_sec: f64,
}

/// Inline native GPU video player backed by `ffmpeg` raw RGBA frame pipe + optional `ffplay` audio.
/// Cleanly terminates child processes on pause, seek, photo switch, or drop.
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
    frame_rx: Option<mpsc::Receiver<FramePacket>>,
    audio_child: Option<Child>,
    video_child: Option<Arc<parking_lot::Mutex<Option<Child>>>>,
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
            frame_rx: None,
            audio_child: None,
            video_child: None,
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
        self.frame_rx = None;
        self.kill_children();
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
            // Decode a single preview frame at the seek position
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

    fn kill_children(&mut self) {
        if let Some(mut child) = self.audio_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(vc) = self.video_child.take() {
            if let Some(mut child) = vc.lock().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn start_single_frame(&mut self, start_sec: f64, ctx: &egui::Context) {
        let Some(meta) = self.meta.clone() else {
            return;
        };
        let (out_w, out_h) = scaled_dims(meta.width, meta.height);
        let source = self.source.clone();
        let (tx, rx) = mpsc::channel();
        self.frame_rx = Some(rx);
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
                        &format!("scale={out_w}:{out_h}"),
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
                        let _ = tx.send(FramePacket {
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
        let stop_flag = Arc::new(AtomicBool::new(false));
        self.stop_flag = stop_flag.clone();
        self.playing = true;
        self.position_sec = start_sec;
        self.error = None;

        // Spawn ffmpeg raw RGBA frame decoder
        let child_res = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &format!("{start_sec:.3}"),
                "-i",
                &self.source,
                "-vf",
                &format!("scale={out_w}:{out_h}"),
                "-r",
                &format!("{TARGET_FPS:.0}"),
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

        // Optional synchronized audio playback via ffplay (silently skipped if ffplay absent or muted)
        if !self.muted {
            if let Ok(audio) = Command::new("ffplay")
                .args([
                    "-nodisp",
                    "-autoexit",
                    "-loglevel",
                    "quiet",
                    "-ss",
                    &format!("{start_sec:.3}"),
                    &self.source,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                self.audio_child = Some(audio);
            }
        }

        let child_slot = Arc::new(parking_lot::Mutex::new(Some(child)));
        self.video_child = Some(child_slot.clone());

        let (tx, rx) = mpsc::channel();
        self.frame_rx = Some(rx);
        let ctx = ctx.clone();

        std::thread::Builder::new()
            .name("photodeck-vid-play".into())
            .spawn(move || {
                let frame_bytes = (out_w as usize) * (out_h as usize) * 4;
                let mut buf = vec![0u8; frame_bytes];
                let frame_dur = Duration::from_secs_f64(1.0 / TARGET_FPS);
                let t0 = Instant::now();
                let mut frame_idx: u64 = 0;

                while !stop_flag.load(Ordering::Relaxed) {
                    if stdout.read_exact(&mut buf).is_err() {
                        break;
                    }
                    let pts_sec = start_sec + (frame_idx as f64 / TARGET_FPS);
                    let image = ColorImage::from_rgba_unmultiplied(
                        [out_w as usize, out_h as usize],
                        &buf,
                    );
                    if tx.send(FramePacket { pts_sec, image }).is_err() {
                        break;
                    }
                    ctx.request_repaint();

                    frame_idx += 1;
                    let target_t = t0 + frame_dur.mul_f64(frame_idx as f64);
                    let now = Instant::now();
                    if target_t > now {
                        let sleep = target_t - now;
                        if sleep <= Duration::from_millis(100) {
                            std::thread::sleep(sleep);
                        }
                    }
                }

                if let Some(mut c) = child_slot.lock().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                ctx.request_repaint();
            })
            .ok();
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let mut latest: Option<FramePacket> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.frame_rx {
            loop {
                match rx.try_recv() {
                    Ok(pkt) => latest = Some(pkt),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if let Some(pkt) = latest {
            self.position_sec = pkt.pts_sec;
            if let Some(tex) = &mut self.texture {
                tex.set(pkt.image, TextureOptions::LINEAR);
            } else {
                self.texture = Some(ctx.load_texture(
                    "inline-video-frame",
                    pkt.image,
                    TextureOptions::LINEAR,
                ));
            }
        }
        if disconnected && self.playing {
            self.playing = false;
            self.frame_rx = None;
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

fn scaled_dims(w: u32, h: u32) -> (u32, u32) {
    let w = w.max(16);
    let h = h.max(16);
    if w <= MAX_VIDEO_WIDTH {
        return ((w / 2) * 2, (h / 2) * 2);
    }
    let scale = MAX_VIDEO_WIDTH as f32 / w as f32;
    let nw = ((w as f32 * scale).round() as u32 / 2).max(8) * 2;
    let nh = ((h as f32 * scale).round() as u32 / 2).max(8) * 2;
    (nw, nh)
}

fn probe_video(source: &str) -> Result<VideoMeta, String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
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
    let width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(640) as u32;
    let height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(360) as u32;
    let duration_sec = val
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    Ok(VideoMeta {
        width,
        height,
        duration_sec,
    })
}

pub fn format_timecode(sec: f64) -> String {
    let total = sec.max(0.0).round() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}
