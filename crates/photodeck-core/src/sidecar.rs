use std::collections::BTreeMap;

use photodeck_proto::{EditOp, EditStack};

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
}
