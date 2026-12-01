use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Cursor};
use std::path::Path;

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ExifInfo {
    pub orientation: u16,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub focal_length: Option<String>,
    pub aperture: Option<String>,
    pub shutter_speed: Option<String>,
    pub iso: Option<String>,
    pub date_taken: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

pub(crate) fn format_camera(make: Option<&str>, model: Option<&str>) -> Option<String> {
    let mk = make.map(str::trim).filter(|s| !s.is_empty());
    let md = model.map(str::trim).filter(|s| !s.is_empty());
    match (mk, md) {
        (Some(mk), Some(md)) => {
            if md
                .to_ascii_lowercase()
                .starts_with(&mk.to_ascii_lowercase())
            {
                Some(md.to_string())
            } else {
                Some(format!("{mk} {md}"))
            }
        }
        (None, Some(md)) => Some(md.to_string()),
        (Some(mk), None) => Some(mk.to_string()),
        (None, None) => None,
    }
}

pub(crate) fn format_focal_length(mm: f64) -> Option<String> {
    if !(mm.is_finite() && mm > 0.0) {
        return None;
    }
    if (mm - mm.round()).abs() < 0.05 {
        Some(format!("{} mm", mm.round() as i64))
    } else {
        Some(format!("{mm:.1} mm"))
    }
}

pub(crate) fn format_aperture(fnum: f64) -> Option<String> {
    if !(fnum.is_finite() && fnum > 0.0) {
        return None;
    }
    if (fnum - fnum.round()).abs() < 0.05 {
        Some(format!("f/{}", fnum.round() as i64))
    } else {
        Some(format!("f/{fnum:.1}"))
    }
}

fn parse_exif_struct(exif_data: &exif::Exif) -> ExifInfo {
    let mut info = ExifInfo {
        orientation: 1,
        ..Default::default()
    };

    if let Some(field) = exif_data.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        && let Some(v) = field.value.get_uint(0)
        && (1..=8).contains(&v)
    {
        info.orientation = v as u16;
    }

    let make = exif_data
        .get_field(exif::Tag::Make, exif::In::PRIMARY)
        .map(|f| {
            f.display_value()
                .to_string()
                .trim()
                .trim_matches('"')
                .to_string()
        });
    let model = exif_data
        .get_field(exif::Tag::Model, exif::In::PRIMARY)
        .map(|f| {
            f.display_value()
                .to_string()
                .trim()
                .trim_matches('"')
                .to_string()
        });
    info.camera = format_camera(make.as_deref(), model.as_deref());

    info.lens = exif_data
        .get_field(exif::Tag::LensModel, exif::In::PRIMARY)
        .map(|f| {
            f.display_value()
                .to_string()
                .trim()
                .trim_matches('"')
                .to_string()
        })
        .filter(|s| !s.is_empty());

    if let Some(field) = exif_data.get_field(exif::Tag::FocalLength, exif::In::PRIMARY)
        && let exif::Value::Rational(ref v) = field.value
        && let Some(r) = v.first()
        && r.denom > 0
    {
        info.focal_length = format_focal_length(r.num as f64 / r.denom as f64);
    }

    if let Some(field) = exif_data.get_field(exif::Tag::FNumber, exif::In::PRIMARY)
        && let exif::Value::Rational(ref v) = field.value
        && let Some(r) = v.first()
        && r.denom > 0
    {
        info.aperture = format_aperture(r.num as f64 / r.denom as f64);
    }

    if let Some(field) = exif_data.get_field(exif::Tag::ExposureTime, exif::In::PRIMARY)
        && let exif::Value::Rational(ref v) = field.value
        && let Some(r) = v.first()
        && r.num > 0
        && r.denom > 0
    {
        let secs = r.num as f64 / r.denom as f64;
        if secs >= 1.0 {
            if (secs - secs.round()).abs() < 0.05 {
                info.shutter_speed = Some(format!("{} s", secs.round() as i64));
            } else {
                info.shutter_speed = Some(format!("{secs:.1} s"));
            }
        } else {
            let inv = (1.0 / secs).round() as u64;
            info.shutter_speed = Some(format!("1/{inv} s"));
        }
    }

    if let Some(field) = exif_data.get_field(exif::Tag::PhotographicSensitivity, exif::In::PRIMARY)
        && let Some(iso) = field.value.get_uint(0)
    {
        info.iso = Some(format!("ISO {iso}"));
    }

    info.date_taken = exif_data
        .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
        .or_else(|| exif_data.get_field(exif::Tag::DateTime, exif::In::PRIMARY))
        .map(|f| {
            f.display_value()
                .to_string()
                .trim()
                .trim_matches('"')
                .to_string()
        })
        .filter(|s| !s.is_empty());

    info.width = exif_data
        .get_field(exif::Tag::PixelXDimension, exif::In::PRIMARY)
        .or_else(|| exif_data.get_field(exif::Tag::ImageWidth, exif::In::PRIMARY))
        .and_then(|f| f.value.get_uint(0));

    info.height = exif_data
        .get_field(exif::Tag::PixelYDimension, exif::In::PRIMARY)
        .or_else(|| exif_data.get_field(exif::Tag::ImageLength, exif::In::PRIMARY))
        .and_then(|f| f.value.get_uint(0));

    info
}

pub fn read_exif_from_path(path: &Path) -> ExifInfo {
    let Ok(file) = File::open(path) else {
        return ExifInfo {
            orientation: 1,
            ..Default::default()
        };
    };
    let mut reader = BufReader::new(file);
    match exif::Reader::new().read_from_container(&mut reader) {
        Ok(exif_data) => parse_exif_struct(&exif_data),
        Err(_) => ExifInfo {
            orientation: 1,
            ..Default::default()
        },
    }
}

pub fn read_exif_from_bytes(bytes: &[u8]) -> ExifInfo {
    let mut cursor = Cursor::new(bytes);
    match exif::Reader::new().read_from_container(&mut cursor) {
        Ok(exif_data) => parse_exif_struct(&exif_data),
        Err(_) => ExifInfo {
            orientation: 1,
            ..Default::default()
        },
    }
}

pub fn read_orientation_from_path(path: &Path) -> u16 {
    read_exif_from_path(path).orientation
}

pub fn apply_orientation(img: image::DynamicImage, orientation: u16) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    #[test]
    fn formats_camera_focal_length_and_aperture_cleanly() {
        assert_eq!(
            format_camera(Some("SONY"), Some("ILCE-7M4")).as_deref(),
            Some("SONY ILCE-7M4")
        );
        assert_eq!(
            format_camera(Some("Canon"), Some("Canon EOS R5")).as_deref(),
            Some("Canon EOS R5")
        );
        assert_eq!(
            format_camera(Some("  "), Some("X-T5")).as_deref(),
            Some("X-T5")
        );
        assert_eq!(format_camera(None, None), None);

        assert_eq!(format_focal_length(35.0).as_deref(), Some("35 mm"));
        assert_eq!(format_focal_length(24.5).as_deref(), Some("24.5 mm"));
        assert_eq!(format_focal_length(0.0), None);
        assert_eq!(format_focal_length(f64::NAN), None);

        assert_eq!(format_aperture(2.0).as_deref(), Some("f/2"));
        assert_eq!(format_aperture(1.4).as_deref(), Some("f/1.4"));
        assert_eq!(format_aperture(-1.0), None);
    }

    #[test]
    fn apply_orientation_swaps_dimensions_on_90_and_270_rotations() {
        let img = DynamicImage::new_rgb8(4, 2);
        let unchanged = apply_orientation(img.clone(), 1);
        assert_eq!((unchanged.width(), unchanged.height()), (4, 2));

        let rotated_90 = apply_orientation(img.clone(), 6);
        assert_eq!((rotated_90.width(), rotated_90.height()), (2, 4));

        let rotated_270 = apply_orientation(img.clone(), 8);
        assert_eq!((rotated_270.width(), rotated_270.height()), (2, 4));

        let rotated_180 = apply_orientation(img, 3);
        assert_eq!((rotated_180.width(), rotated_180.height()), (4, 2));
    }
}
