use std::io::Cursor;

use exif::{In, Reader, Tag, Value};
use photodeck_proto::ExifMetadata;

/// Parse EXIF metadata directly from raw image bytes (WASM-safe, zero FS access).
pub fn read_exif_from_bytes(bytes: &[u8]) -> ExifMetadata {
    let mut meta = ExifMetadata::default();
    let mut cursor = Cursor::new(bytes);
    let Ok(exif_data) = Reader::new().read_from_container(&mut cursor) else {
        return meta;
    };

    let get_str = |tag: Tag| -> Option<String> {
        exif_data
            .get_field(tag, In::PRIMARY)
            .map(|f| f.display_value().with_unit(&exif_data).to_string())
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
    };

    meta.make = get_str(Tag::Make);
    meta.model = get_str(Tag::Model);
    meta.lens = get_str(Tag::LensModel);
    meta.date_taken = get_str(Tag::DateTimeOriginal).or_else(|| get_str(Tag::DateTime));
    meta.focal_length = get_str(Tag::FocalLength);
    meta.aperture = get_str(Tag::FNumber);
    meta.exposure_time = get_str(Tag::ExposureTime);
    meta.iso = get_str(Tag::PhotographicSensitivity);

    if let Some(f) = exif_data.get_field(Tag::Orientation, In::PRIMARY) {
        if let Some(v) = f.value.get_uint(0) {
            meta.orientation = Some(v);
        }
    }

    meta.gps_lat = parse_gps_coord(&exif_data, Tag::GPSLatitude, Tag::GPSLatitudeRef, b'S');
    meta.gps_lon = parse_gps_coord(&exif_data, Tag::GPSLongitude, Tag::GPSLongitudeRef, b'W');

    meta
}

fn parse_gps_coord(exif_data: &exif::Exif, coord_tag: Tag, ref_tag: Tag, neg_ref: u8) -> Option<f64> {
    let field = exif_data.get_field(coord_tag, In::PRIMARY)?;
    let Value::Rational(ref rats) = field.value else {
        return None;
    };
    if rats.len() < 3 {
        return None;
    }
    let deg = rats[0].to_f64();
    let min = rats[1].to_f64();
    let sec = rats[2].to_f64();
    if !deg.is_finite() || !min.is_finite() || !sec.is_finite() {
        return None;
    }
    let mut val = deg + min / 60.0 + sec / 3600.0;
    if let Some(ref_field) = exif_data.get_field(ref_tag, In::PRIMARY) {
        if let Value::Ascii(ref vecs) = ref_field.value {
            if vecs.first().and_then(|v| v.first()).copied() == Some(neg_ref) {
                val = -val;
            }
        }
    }
    Some(val)
}
