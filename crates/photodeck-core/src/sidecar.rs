use std::collections::BTreeMap;

use photodeck_proto::{EditOp, EditStack, RedEyeSpot, RetouchStroke};

/// Per-photo metadata extracted from a folder's `.photodeck.ini` sidecar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PhotoSidecarEntry {
    pub starred: bool,
    pub caption: String,
    pub edits: EditStack,
}

/// Lossless representation of a per-folder INI sidecar file (`.photodeck.ini`).
/// Preserves unknown sections and keys so user metadata is never lost on round-trip.
#[derive(Debug, Clone, Default)]
pub struct FolderSidecar {
    /// Ordered sections: section_name -> ordered list of (key, value) pairs.
    sections: Vec<(String, Vec<(String, String)>)>,
}

impl FolderSidecar {
    pub fn parse(content: &str) -> Self {
        let mut ini = Self::default();
        let mut current_section: Option<usize> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
                let sec = line[1..line.len() - 1].to_string();
                if let Some(idx) = ini.sections.iter().position(|(name, _)| name == &sec) {
                    current_section = Some(idx);
                } else {
                    ini.sections.push((sec, Vec::new()));
                    current_section = Some(ini.sections.len() - 1);
                }
            } else if let Some((k, v)) = line.split_once('=') {
                if let Some(idx) = current_section {
                    let key = k.trim().to_string();
                    let val = v.trim().to_string();
                    let pairs = &mut ini.sections[idx].1;
                    if let Some(existing) =
                        pairs.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(&key))
                    {
                        existing.1 = val;
                    } else {
                        pairs.push((key, val));
                    }
                }
            }
        }
        ini
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        for (sec, pairs) in &self.sections {
            if pairs.is_empty() {
                continue;
            }
            out.push('[');
            out.push_str(sec);
            out.push_str("]\n");
            for (k, v) in pairs {
                out.push_str(k);
                out.push('=');
                out.push_str(v);
                out.push('\n');
            }
        }
        out
    }

    pub fn photo_entries(&self) -> BTreeMap<String, PhotoSidecarEntry> {
        let mut map = BTreeMap::new();
        for (sec, pairs) in &self.sections {
            if sec.eq_ignore_ascii_case("Folder")
                || sec.eq_ignore_ascii_case("Contacts")
                || sec.eq_ignore_ascii_case("encoding")
            {
                continue;
            }
            let mut entry = PhotoSidecarEntry::default();
            let mut rotate_turns: u8 = 0;
            let mut filter_ops = Vec::new();

            for (k, v) in pairs {
                match k.to_ascii_lowercase().as_str() {
                    "star" => {
                        entry.starred = v.eq_ignore_ascii_case("yes")
                            || v == "1"
                            || v.eq_ignore_ascii_case("true")
                    }
                    "caption" => entry.caption = v.clone(),
                    "rotate" => {
                        if let Some(turns) = parse_rotate(v) {
                            rotate_turns = turns % 4;
                        }
                    }
                    "filters" => {
                        filter_ops = parse_filters(v);
                    }
                    _ => {}
                }
            }
            if rotate_turns != 0 {
                entry.edits.ops.push(EditOp::Rotate {
                    turns: rotate_turns,
                });
            }
            entry.edits.ops.extend(filter_ops);
            map.insert(sec.clone(), entry);
        }
        map
    }

    pub fn get_photo(&self, filename: &str) -> PhotoSidecarEntry {
        let entries = self.photo_entries();
        entries
            .get(filename)
            .or_else(|| {
                entries
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(filename))
                    .map(|(_, v)| v)
            })
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_photo(&mut self, filename: &str, entry: &PhotoSidecarEntry) {
        let idx = if let Some(i) = self
            .sections
            .iter()
            .position(|(name, _)| name.eq_ignore_ascii_case(filename))
        {
            i
        } else {
            self.sections.push((filename.to_string(), Vec::new()));
            self.sections.len() - 1
        };

        let pairs = &mut self.sections[idx].1;
        set_or_remove(
            pairs,
            "star",
            if entry.starred {
                Some("yes".to_string())
            } else {
                None
            },
        );
        set_or_remove(
            pairs,
            "caption",
            if entry.caption.is_empty() {
                None
            } else {
                Some(entry.caption.replace(['\r', '\n'], " "))
            },
        );

        let total_turns: u8 = entry
            .edits
            .ops
            .iter()
            .filter_map(|op| match op {
                EditOp::Rotate { turns } => Some(*turns as u32),
                _ => None,
            })
            .sum::<u32>() as u8
            % 4;

        set_or_remove(
            pairs,
            "rotate",
            if total_turns != 0 {
                Some(format!("rotate({total_turns})"))
            } else {
                None
            },
        );

        let filters_str = serialize_filters(&entry.edits.ops);
        set_or_remove(
            pairs,
            "filters",
            if filters_str.is_empty() {
                None
            } else {
                Some(filters_str)
            },
        );
    }
}

fn set_or_remove(pairs: &mut Vec<(String, String)>, key: &str, value: Option<String>) {
    if let Some(val) = value {
        if let Some(existing) = pairs.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            existing.1 = val;
        } else {
            pairs.push((key.to_string(), val));
        }
    } else {
        pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
    }
}

fn parse_rotate(v: &str) -> Option<u8> {
    let s = v.trim();
    if let Some(inner) = s.strip_prefix("rotate(").and_then(|x| x.strip_suffix(')')) {
        return inner.trim().parse::<u8>().ok();
    }
    s.parse::<u8>().ok()
}

/// Decode compact 64-bit hex crop rectangle (`left, top, right, bottom` as 16-bit ints).
pub fn decode_crop64(hex: &str) -> Option<(f32, f32, f32, f32)> {
    let cleaned = hex.trim().trim_start_matches("0x").trim_start_matches("0X");
    let packed = u64::from_str_radix(cleaned, 16).ok()?;
    let left = ((packed >> 48) & 0xFFFF) as f32 / 65535.0;
    let top = ((packed >> 32) & 0xFFFF) as f32 / 65535.0;
    let right = ((packed >> 16) & 0xFFFF) as f32 / 65535.0;
    let bottom = (packed & 0xFFFF) as f32 / 65535.0;
    if right > left && bottom > top {
        Some((left, top, right, bottom))
    } else {
        None
    }
}

/// Encode normalized crop rectangle into compact 16-hex-char representation.
pub fn encode_crop64(left: f32, top: f32, right: f32, bottom: f32) -> String {
    let to_u16 = |v: f32| -> u64 { (v.clamp(0.0, 1.0) * 65535.0).round() as u64 };
    let packed =
        (to_u16(left) << 48) | (to_u16(top) << 32) | (to_u16(right) << 16) | to_u16(bottom);
    format!("{packed:016x}")
}

/// Parse semicolon-separated `filters=...;` chain.
pub fn parse_filters(raw: &str) -> Vec<EditOp> {
    let mut ops = Vec::new();
    for token in raw.split(';') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Some((name, args_str)) = token.split_once('=') else {
            continue;
        };
        let args: Vec<&str> = args_str.split(',').map(|s| s.trim()).collect();
        let farg = |idx: usize, default: f32| -> f32 {
            args.get(idx)
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(default)
        };

        match name {
            "crop64" => {
                if let Some(hex) = args.get(1) {
                    if let Some((left, top, right, bottom)) = decode_crop64(hex) {
                        ops.push(EditOp::Crop {
                            left,
                            top,
                            right,
                            bottom,
                        });
                    }
                }
            }
            "tilt" => {
                let norm = farg(1, 0.0);
                let angle_deg = (norm * 10.0).clamp(-10.0, 10.0);
                if angle_deg.abs() > 0.01 {
                    ops.push(EditOp::Straighten { angle_deg });
                }
            }
            "enhance" => ops.push(EditOp::FeelingLucky),
            "autolight" | "autocontrast" => ops.push(EditOp::AutoContrast),
            "autocolor" => ops.push(EditOp::AutoColor),
            "finetune2" | "finetune" => {
                let fill_light = farg(1, 0.0).clamp(0.0, 1.0);
                let highlights = farg(2, 0.0).clamp(0.0, 1.0);
                let shadows = farg(3, 0.0).clamp(0.0, 1.0);
                let color_temp = farg(4, 0.0).clamp(-1.0, 1.0);
                ops.push(EditOp::Tuning {
                    fill_light,
                    highlights,
                    shadows,
                    color_temp,
                });
            }
            "fill" => {
                let fill_light = farg(1, 0.0).clamp(0.0, 1.0);
                ops.push(EditOp::Tuning {
                    fill_light,
                    highlights: 0.0,
                    shadows: 0.0,
                    color_temp: 0.0,
                });
            }
            "bw" => ops.push(EditOp::Bw),
            "sepia" => ops.push(EditOp::Sepia),
            "warm" => ops.push(EditOp::Warmify),
            "sat" => {
                let amount = farg(1, 0.0).clamp(-1.0, 1.0);
                ops.push(EditOp::Saturation { amount });
            }
            "unsharp2" | "unsharp" => {
                let amount = farg(1, 0.6).clamp(0.0, 3.0);
                ops.push(EditOp::Sharpen { amount });
            }
            "vignette" | "Vignette" => {
                let strength = farg(1, 0.5).clamp(0.0, 1.0);
                let radius = farg(2, 0.65).clamp(0.1, 1.0);
                ops.push(EditOp::Vignette { strength, radius });
            }
            "invert" | "Invert" => ops.push(EditOp::Invert),
            "clarity" => {
                let amount = farg(1, 0.4).clamp(0.0, 1.0);
                if amount > 0.01 {
                    ops.push(EditOp::Clarity { amount });
                }
            }
            "filteredbw" => {
                let hue_deg = farg(1, 0.0).rem_euclid(360.0);
                ops.push(EditOp::FilteredBw { hue_deg });
            }
            "gradtint" => {
                let hue_deg = farg(1, 210.0).rem_euclid(360.0);
                let strength = farg(2, 0.5).clamp(0.0, 1.0);
                let horizon = farg(3, 0.55).clamp(0.1, 0.95);
                if strength > 0.01 {
                    ops.push(EditOp::GraduatedTint {
                        hue_deg,
                        strength,
                        horizon,
                    });
                }
            }
            "focalbw" => {
                let center_x = farg(1, 0.5).clamp(0.0, 1.0);
                let center_y = farg(2, 0.5).clamp(0.0, 1.0);
                let radius = farg(3, 0.3).clamp(0.05, 0.95);
                let softness = farg(4, 0.25).clamp(0.02, 0.8);
                ops.push(EditOp::FocalBw {
                    center_x,
                    center_y,
                    radius,
                    softness,
                });
            }
            "softfocus" => {
                let center_x = farg(1, 0.5).clamp(0.0, 1.0);
                let center_y = farg(2, 0.5).clamp(0.0, 1.0);
                let radius = farg(3, 0.28).clamp(0.05, 0.95);
                let amount = farg(4, 0.6).clamp(0.0, 1.0);
                if amount > 0.01 {
                    ops.push(EditOp::SoftFocus {
                        center_x,
                        center_y,
                        radius,
                        amount,
                    });
                }
            }
            "text" => {
                let x = farg(1, 0.5).clamp(0.0, 1.0);
                let y = farg(2, 0.88).clamp(0.0, 1.0);
                let size = farg(3, 0.05).clamp(0.015, 0.2);
                let color = args.get(4).copied().unwrap_or("#FFFFFF").to_string();
                let encoded = args.get(5).copied().unwrap_or("");
                let text = unescape_sidecar_text(encoded);
                if !text.trim().is_empty() {
                    ops.push(EditOp::TextOverlay {
                        text,
                        x,
                        y,
                        size,
                        color,
                    });
                }
            }
            "retouch" => {
                let mut strokes = Vec::new();
                if let Some(list) = args.get(1) {
                    for seg in list.split('|') {
                        let nums: Vec<f32> = seg
                            .split(':')
                            .filter_map(|s| s.parse::<f32>().ok())
                            .collect();
                        if nums.len() == 5 {
                            strokes.push(RetouchStroke {
                                dst_x: nums[0].clamp(0.0, 1.0),
                                dst_y: nums[1].clamp(0.0, 1.0),
                                src_x: nums[2].clamp(0.0, 1.0),
                                src_y: nums[3].clamp(0.0, 1.0),
                                radius: nums[4].clamp(0.005, 0.2),
                            });
                        }
                    }
                }
                if !strokes.is_empty() {
                    ops.push(EditOp::Retouch { strokes });
                }
            }
            "redeye" => {
                let mut spots = Vec::new();
                if let Some(list) = args.get(1) {
                    for seg in list.split('|') {
                        let nums: Vec<f32> = seg
                            .split(':')
                            .filter_map(|s| s.parse::<f32>().ok())
                            .collect();
                        if nums.len() == 3 {
                            spots.push(RedEyeSpot {
                                x: nums[0].clamp(0.0, 1.0),
                                y: nums[1].clamp(0.0, 1.0),
                                radius: nums[2].clamp(0.005, 0.15),
                            });
                        }
                    }
                }
                if !spots.is_empty() {
                    ops.push(EditOp::RedEye { spots });
                }
            }
            "vtrim" => {
                let start_sec = farg(1, 0.0).max(0.0);
                let end_val = farg(2, -1.0);
                let end_sec = if end_val > start_sec {
                    Some(end_val)
                } else {
                    None
                };
                ops.push(EditOp::VideoTrim { start_sec, end_sec });
            }
            _ => {}
        }
    }
    ops
}

/// Serialize edit operations into semicolon-separated `filters=...;` format (excluding `Rotate`).
pub fn serialize_filters(ops: &[EditOp]) -> String {
    let mut parts = Vec::new();
    for op in ops {
        match op {
            EditOp::Rotate { .. } => {}
            EditOp::Crop {
                left,
                top,
                right,
                bottom,
            } => {
                parts.push(format!(
                    "crop64=1,{}",
                    encode_crop64(*left, *top, *right, *bottom)
                ));
            }
            EditOp::Straighten { angle_deg } => {
                let norm = (angle_deg / 10.0).clamp(-1.0, 1.0);
                parts.push(format!("tilt=1,{norm:.6},0"));
            }
            EditOp::FeelingLucky => parts.push("enhance=1".to_string()),
            EditOp::AutoContrast => parts.push("autolight=1".to_string()),
            EditOp::AutoColor => parts.push("autocolor=1".to_string()),
            EditOp::Tuning {
                fill_light,
                highlights,
                shadows,
                color_temp,
            } => {
                parts.push(format!(
                    "finetune2=1,{fill_light:.6},{highlights:.6},{shadows:.6},{color_temp:.6},0"
                ));
            }
            EditOp::Bw => parts.push("bw=1".to_string()),
            EditOp::Sepia => parts.push("sepia=1".to_string()),
            EditOp::Warmify => parts.push("warm=1".to_string()),
            EditOp::Saturation { amount } => parts.push(format!("sat=1,{amount:.6}")),
            EditOp::Sharpen { amount } => parts.push(format!("unsharp2=1,{amount:.6}")),
            EditOp::Vignette { strength, radius } => {
                parts.push(format!("vignette=1,{strength:.6},{radius:.6}"))
            }
            EditOp::Invert => parts.push("invert=1".to_string()),
            EditOp::Clarity { amount } => parts.push(format!("clarity=1,{amount:.4}")),
            EditOp::FilteredBw { hue_deg } => parts.push(format!("filteredbw=1,{hue_deg:.2}")),
            EditOp::GraduatedTint {
                hue_deg,
                strength,
                horizon,
            } => parts.push(format!("gradtint=1,{hue_deg:.2},{strength:.4},{horizon:.4}")),
            EditOp::FocalBw {
                center_x,
                center_y,
                radius,
                softness,
            } => parts.push(format!(
                "focalbw=1,{center_x:.4},{center_y:.4},{radius:.4},{softness:.4}"
            )),
            EditOp::SoftFocus {
                center_x,
                center_y,
                radius,
                amount,
            } => parts.push(format!(
                "softfocus=1,{center_x:.4},{center_y:.4},{radius:.4},{amount:.4}"
            )),
            EditOp::TextOverlay {
                text,
                x,
                y,
                size,
                color,
            } => {
                let safe_color = if color.starts_with('#') && color.len() == 7 {
                    color.as_str()
                } else {
                    "#FFFFFF"
                };
                parts.push(format!(
                    "text=1,{x:.4},{y:.4},{size:.4},{safe_color},{}",
                    escape_sidecar_text(text)
                ));
            }
            EditOp::Retouch { strokes } => {
                if !strokes.is_empty() {
                    let encoded: Vec<String> = strokes
                        .iter()
                        .map(|s| {
                            format!(
                                "{:.4}:{:.4}:{:.4}:{:.4}:{:.4}",
                                s.dst_x, s.dst_y, s.src_x, s.src_y, s.radius
                            )
                        })
                        .collect();
                    parts.push(format!("retouch=1,{}", encoded.join("|")));
                }
            }
            EditOp::RedEye { spots } => {
                if !spots.is_empty() {
                    let encoded: Vec<String> = spots
                        .iter()
                        .map(|s| format!("{:.4}:{:.4}:{:.4}", s.x, s.y, s.radius))
                        .collect();
                    parts.push(format!("redeye=1,{}", encoded.join("|")));
                }
            }
            EditOp::VideoTrim { start_sec, end_sec } => {
                let end_v = end_sec.unwrap_or(-1.0);
                parts.push(format!("vtrim=1,{start_sec:.3},{end_v:.3}"));
            }
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{};", parts.join(";"))
    }
}

fn escape_sidecar_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ',' => out.push_str("%2C"),
            ';' => out.push_str("%3B"),
            '=' => out.push_str("%3D"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_sidecar_text(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_crop64() {
        let hex = encode_crop64(0.1, 0.2, 0.9, 0.8);
        let (l, t, r, b) = decode_crop64(&hex).unwrap();
        assert!((l - 0.1).abs() < 1e-4);
        assert!((t - 0.2).abs() < 1e-4);
        assert!((r - 0.9).abs() < 1e-4);
        assert!((b - 0.8).abs() < 1e-4);
    }

    #[test]
    fn preserves_unknown_sections_and_keys() {
        let sample = "\
[Folder]
name=Summer Trip
[IMG_001.JPG]
custom_tag=12345
star=yes
rotate=rotate(1)
filters=enhance=1;bw=1;
";
        let mut ini = FolderSidecar::parse(sample);
        let mut photo = ini.get_photo("IMG_001.JPG");
        assert!(photo.starred);
        assert_eq!(photo.edits.ops.len(), 3);
        photo.caption = "Sunset beach".to_string();
        ini.set_photo("IMG_001.JPG", &photo);

        let serialized = ini.serialize();
        assert!(serialized.contains("[Folder]"));
        assert!(serialized.contains("custom_tag=12345"));
        assert!(serialized.contains("caption=Sunset beach"));
        assert!(serialized.contains("rotate=rotate(1)"));
        assert!(serialized.contains("filters=enhance=1;bw=1;"));
    }

    #[test]
    fn round_trips_milestone4_editing_depth_ops() {
        let ops = vec![
            EditOp::Clarity { amount: 0.65 },
            EditOp::FilteredBw { hue_deg: 35.0 },
            EditOp::GraduatedTint {
                hue_deg: 210.0,
                strength: 0.5,
                horizon: 0.6,
            },
            EditOp::FocalBw {
                center_x: 0.45,
                center_y: 0.55,
                radius: 0.3,
                softness: 0.25,
            },
            EditOp::SoftFocus {
                center_x: 0.5,
                center_y: 0.5,
                radius: 0.28,
                amount: 0.6,
            },
            EditOp::TextOverlay {
                text: "Hello, 2026; OK=100%".into(),
                x: 0.5,
                y: 0.88,
                size: 0.06,
                color: "#00C9A7".into(),
            },
            EditOp::Retouch {
                strokes: vec![RetouchStroke {
                    dst_x: 0.5,
                    dst_y: 0.5,
                    src_x: 0.4,
                    src_y: 0.4,
                    radius: 0.04,
                }],
            },
            EditOp::RedEye {
                spots: vec![RedEyeSpot {
                    x: 0.35,
                    y: 0.42,
                    radius: 0.03,
                }],
            },
        ];
        let ser = serialize_filters(&ops);
        let parsed = parse_filters(&ser);
        assert_eq!(parsed.len(), ops.len(), "serialized: {ser}");
        match &parsed[5] {
            EditOp::TextOverlay { text, color, .. } => {
                assert_eq!(text, "Hello, 2026; OK=100%");
                assert_eq!(color, "#00C9A7");
            }
            other => panic!("expected TextOverlay, got {other:?}"),
        }
    }
}
