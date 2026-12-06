//! Fast numeric EXIF extraction for series grouping (local files, Pure-Rust Canon CR3 CMT1/CMT2,
//! and server-extracted Immich EXIF).

use std::fs::File;
use std::io::{BufReader, Cursor};
use std::path::Path;

use crate::integration::immich::client::ImmichAsset;
use crate::preview::jpeg_meta::read_up_to;
use crate::preview::raw_extract::extract_embedded_jpeg;
use crate::scanner::{MediaKind, classify_extension};

/// Canon CR3 metadata UUID (`85c0b687-820f-11e0-8111-f4ce462b6a48`).
const CANON_CR3_META_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];
const CR3_HEADER_READ_BYTES: usize = 256 * 1024;

/// EXIF `ExposureMode` value `2` indicates camera Auto Exposure Bracketing (AEB).
pub const EXIF_EXPOSURE_MODE_AUTO_BRACKET: u16 = 2;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureInfo {
    /// Original capture time (`DateTimeOriginal` + `SubSecTimeOriginal`) in Unix epoch ms.
    pub t_ms: i64,
    /// Deterministic 64-bit FNV-1a hash of BodySerialNumber (fallback: Make + Model).
    pub body_hash: u64,
    pub exposure_s: Option<f32>,
    pub f_number: Option<f32>,
    pub iso: Option<f32>,
    pub focal_mm: Option<f32>,
    /// EXIF `ExposureMode` (`0xA402`: `0` = Auto, `1` = Manual, `2` = AutoBracket).
    pub exposure_mode: Option<u16>,
    /// EXIF `ExposureBiasValue` (`0x9204`) in EV stops (positive = brighter).
    pub exposure_bias_ev: Option<f32>,
}

impl CaptureInfo {
    /// True when the camera explicitly flagged Auto Exposure Bracketing (`ExposureMode == 2`).
    pub fn is_auto_bracket(&self) -> bool {
        self.exposure_mode == Some(EXIF_EXPOSURE_MODE_AUTO_BRACKET)
    }

    /// Absolute EV at ISO 100 (`log2(N² / t) - log2(ISO / 100)`).
    /// Returns `None` for manual lenses (`f_number == 0`) or incomplete exposure metadata.
    pub fn ev100(&self) -> Option<f32> {
        let f = self.f_number.filter(|&v| v.is_finite() && v > 0.0)?;
        let t = self.exposure_s.filter(|&v| v.is_finite() && v > 0.0)?;
        let iso = self.iso.filter(|&v| v.is_finite() && v > 0.0)?;
        let ev = (f * f / t).log2() - (iso / 100.0).log2();
        ev.is_finite().then_some(ev)
    }

    /// Signed exposure difference `EV100(self) - EV100(other)` (negative means `self` is brighter).
    /// Falls back to shutter+ISO relative EV when aperture is absent (manual/adapted lenses),
    /// and to `ExposureBiasValue` difference when shutter/ISO are unavailable.
    pub fn relative_ev_diff(&self, other: &Self) -> Option<f32> {
        if let (Some(a), Some(b)) = (self.ev100(), other.ev100()) {
            return Some(a - b);
        }
        if let (Some(t_a), Some(t_b)) = (
            self.exposure_s.filter(|&v| v.is_finite() && v > 0.0),
            other.exposure_s.filter(|&v| v.is_finite() && v > 0.0),
        ) {
            let iso_a = self
                .iso
                .filter(|&v| v.is_finite() && v > 0.0)
                .unwrap_or(100.0);
            let iso_b = other
                .iso
                .filter(|&v| v.is_finite() && v > 0.0)
                .unwrap_or(100.0);
            let diff = (t_b / t_a).log2() - (iso_a / iso_b).log2();
            if diff.is_finite() {
                return Some(diff);
            }
        }
        if let (Some(ba), Some(bb)) = (
            self.exposure_bias_ev.filter(|v| v.is_finite()),
            other.exposure_bias_ev.filter(|v| v.is_finite()),
        ) {
            let diff = bb - ba;
            if diff.is_finite() {
                return Some(diff);
            }
        }
        None
    }

    /// True if both shots share matching aperture and focal length within APEX/zoom-creep tolerances.
    pub fn same_lens_settings(&self, other: &Self) -> bool {
        let aperture_ok = match (self.f_number, other.f_number) {
            (Some(a), Some(b)) => {
                let tol = 0.15f32.max(a.max(b) * 0.03);
                (a - b).abs() <= tol
            }
            (None, None) => true,
            _ => false,
        };
        let focal_ok = match (self.focal_mm, other.focal_mm) {
            (Some(a), Some(b)) => {
                let tol = 1.0f32.max(a.max(b) * 0.02);
                (a - b).abs() <= tol
            }
            (None, None) => true,
            _ => false,
        };
        aperture_ok && focal_ok
    }

    /// True if both shots share identical exposure, aperture, and focal length (Focus-Stack check).
    pub fn same_exposure_settings(&self, other: &Self) -> bool {
        let ev_ok = self.relative_ev_diff(other).is_some_and(|d| d.abs() < 0.12);
        ev_ok && self.same_lens_settings(other)
    }
}

/// Deterministic 64-bit FNV-1a hash (stable across Rust releases & platforms for `series:` tag IDs).
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub fn hash_camera_body(serial: Option<&str>, make: Option<&str>, model: Option<&str>) -> u64 {
    if let Some(s) = serial.map(str::trim).filter(|s| !s.is_empty()) {
        return fnv1a_64(s.as_bytes());
    }
    let mk = make.map(str::trim).unwrap_or_default();
    let md = model.map(str::trim).unwrap_or_default();
    if mk.is_empty() && md.is_empty() {
        return 0;
    }
    let combined = format!("{mk}|{md}").to_ascii_lowercase();
    fnv1a_64(combined.as_bytes())
}

/// Formats a stable `YYYYMMDD-HHMMSS-mmm-<4hex>` identifier for `series:<kind>:<id>` tags.
pub fn format_series_tag_id(t_ms: i64, body_hash: u64) -> String {
    let secs = t_ms.div_euclid(1000);
    let ms = t_ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days inverse algorithm
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!(
        "{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}-{ms:03}-{:04x}",
        (body_hash & 0xffff) as u16
    )
}

/// Parses EXIF (`YYYY:MM:DD HH:MM:SS`) or RFC 3339 (`YYYY-MM-DDTHH:MM:SS.SSS...`) timestamps
/// plus optional EXIF `SubSecTimeOriginal` into Unix epoch milliseconds.
pub fn parse_capture_timestamp_ms(datetime: &str, subsec: Option<&str>) -> Option<i64> {
    let s = datetime.trim().trim_matches('"');
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }

    // Extract fractional seconds either from explicit SubSec tag or inline `.123`
    let frac_str = subsec
        .map(|v| v.trim().trim_matches('"'))
        .filter(|v| !v.is_empty())
        .or_else(|| {
            let tail = s.get(19..)?;
            let after_dot = tail.strip_prefix('.')?;
            let digits: String = after_dot
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if digits.is_empty() {
                None
            } else {
                // Handled below via inline parsing
                Some(after_dot)
            }
        });

    let ms = frac_str.map(parse_subsec_ms).unwrap_or(0);
    let tz_offset_secs = s.get(19..).map(parse_tz_offset_secs).unwrap_or(0);

    // Howard Hinnant's days-from-civil algorithm
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;

    let total_secs = days_since_epoch * 86_400 + hour * 3_600 + min * 60 + sec - tz_offset_secs;
    Some(total_secs * 1_000 + ms)
}

/// Parses a trailing RFC 3339 / ISO 8601 timezone offset (`Z`, `+HH:MM`, `-HH:MM`, `+HHMM`,
/// `-HHMM`, `+HH`, `-HH`) after any optional fractional seconds and returns the offset in
/// seconds east of UTC (subtract from local wall time to obtain UTC).
pub fn parse_tz_offset_secs(tail: &str) -> i64 {
    let after_frac = if let Some(rest) = tail.strip_prefix('.') {
        rest.trim_start_matches(|c: char| c.is_ascii_digit())
    } else {
        tail
    };
    let tz = after_frac.trim();
    let (sign, rest) = if let Some(r) = tz.strip_prefix('+') {
        (1i64, r)
    } else if let Some(r) = tz.strip_prefix('-') {
        (-1i64, r)
    } else {
        return 0;
    };
    let (h_str, m_str) = if let Some((h, m)) = rest.split_once(':') {
        (h, m.get(0..2).unwrap_or(m))
    } else if let (Some(h), Some(m)) = (rest.get(0..2), rest.get(2..4)) {
        (h, m)
    } else if rest.len() == 2 {
        (rest, "00")
    } else {
        return 0;
    };
    let (Ok(h), Ok(m)) = (h_str.parse::<i64>(), m_str.parse::<i64>()) else {
        return 0;
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
        return 0;
    }
    sign * (h * 3_600 + m * 60)
}

fn parse_subsec_ms(raw: &str) -> i64 {
    let digits: Vec<u8> = raw
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .take(3)
        .collect();
    if digits.is_empty() {
        return 0;
    }
    let mut val = 0i64;
    for &d in &digits {
        val = val * 10 + i64::from(d - b'0');
    }
    match digits.len() {
        1 => val * 100,
        2 => val * 10,
        _ => val,
    }
}

fn parse_exposure_str(raw: &str) -> Option<f32> {
    let s = raw.trim().trim_end_matches('s').trim();
    if let Some((num, den)) = s.split_once('/') {
        let n: f32 = num.trim().parse().ok()?;
        let d: f32 = den.trim().parse().ok()?;
        if n > 0.0 && d > 0.0 && n.is_finite() && d.is_finite() {
            return Some(n / d);
        }
        return None;
    }
    let v: f32 = s.parse().ok()?;
    (v > 0.0 && v.is_finite()).then_some(v)
}

#[derive(Default)]
struct RawExifFields {
    date_original: Option<String>,
    subsec_original: Option<String>,
    body_serial: Option<String>,
    make: Option<String>,
    model: Option<String>,
    exposure_s: Option<f32>,
    f_number: Option<f32>,
    iso: Option<f32>,
    focal_mm: Option<f32>,
    exposure_mode: Option<u16>,
    exposure_bias_ev: Option<f32>,
}

impl RawExifFields {
    fn absorb(&mut self, exif_data: &exif::Exif) {
        let str_tag = |tag: exif::Tag| -> Option<String> {
            exif_data
                .get_field(tag, exif::In::PRIMARY)
                .map(|f| {
                    f.display_value()
                        .to_string()
                        .trim()
                        .trim_matches('"')
                        .to_string()
                })
                .filter(|s| !s.is_empty())
        };
        let rat_tag = |tag: exif::Tag| -> Option<f32> {
            let field = exif_data.get_field(tag, exif::In::PRIMARY)?;
            if let exif::Value::Rational(ref v) = field.value
                && let Some(r) = v.first()
                && r.num > 0
                && r.denom > 0
            {
                let val = r.num as f32 / r.denom as f32;
                return val.is_finite().then_some(val);
            }
            None
        };
        let srat_tag = |tag: exif::Tag| -> Option<f32> {
            let field = exif_data.get_field(tag, exif::In::PRIMARY)?;
            if let exif::Value::SRational(ref v) = field.value
                && let Some(r) = v.first()
                && r.denom != 0
            {
                let val = r.num as f32 / r.denom as f32;
                return val.is_finite().then_some(val);
            }
            None
        };

        if self.date_original.is_none() {
            self.date_original = str_tag(exif::Tag::DateTimeOriginal)
                .or_else(|| str_tag(exif::Tag::DateTimeDigitized))
                .or_else(|| str_tag(exif::Tag::DateTime));
        }
        if self.subsec_original.is_none() {
            self.subsec_original = str_tag(exif::Tag::SubSecTimeOriginal)
                .or_else(|| str_tag(exif::Tag::SubSecTimeDigitized));
        }
        if self.body_serial.is_none() {
            self.body_serial = str_tag(exif::Tag::BodySerialNumber);
        }
        if self.make.is_none() {
            self.make = str_tag(exif::Tag::Make);
        }
        if self.model.is_none() {
            self.model = str_tag(exif::Tag::Model);
        }
        if self.exposure_s.is_none() {
            self.exposure_s = rat_tag(exif::Tag::ExposureTime);
        }
        if self.f_number.is_none() {
            self.f_number = rat_tag(exif::Tag::FNumber);
        }
        if self.iso.is_none() {
            self.iso = exif_data
                .get_field(exif::Tag::PhotographicSensitivity, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
                .filter(|&v| v > 0)
                .map(|v| v as f32);
        }
        if self.focal_mm.is_none() {
            self.focal_mm = rat_tag(exif::Tag::FocalLength);
        }
        if self.exposure_mode.is_none() {
            self.exposure_mode = exif_data
                .get_field(exif::Tag::ExposureMode, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
                .and_then(|v| u16::try_from(v).ok());
        }
        if self.exposure_bias_ev.is_none() {
            self.exposure_bias_ev = srat_tag(exif::Tag::ExposureBiasValue);
        }
    }

    /// Canon CR3 `CMT2` stores ExifIFD tags directly inside IFD0, so `kamadak-exif` assigns
    /// `Context::Tiff` instead of `Context::Exif`. Match by raw 16-bit EXIF tag number.
    fn absorb_by_tag_number(&mut self, exif_data: &exif::Exif) {
        let as_str = |f: &exif::Field| -> Option<String> {
            let s = f
                .display_value()
                .to_string()
                .trim()
                .trim_matches('"')
                .to_string();
            (!s.is_empty()).then_some(s)
        };
        let as_rat = |f: &exif::Field| -> Option<f32> {
            if let exif::Value::Rational(ref v) = f.value
                && let Some(r) = v.first()
                && r.num > 0
                && r.denom > 0
            {
                let val = r.num as f32 / r.denom as f32;
                return val.is_finite().then_some(val);
            }
            None
        };
        let as_srat = |f: &exif::Field| -> Option<f32> {
            if let exif::Value::SRational(ref v) = f.value
                && let Some(r) = v.first()
                && r.denom != 0
            {
                let val = r.num as f32 / r.denom as f32;
                return val.is_finite().then_some(val);
            }
            None
        };

        for f in exif_data.fields() {
            match f.tag.number() {
                0x010F if self.make.is_none() => self.make = as_str(f),
                0x0110 if self.model.is_none() => self.model = as_str(f),
                0x9003 if self.date_original.is_none() => self.date_original = as_str(f),
                0x9004 if self.date_original.is_none() => self.date_original = as_str(f),
                0x9291 if self.subsec_original.is_none() => self.subsec_original = as_str(f),
                0x9292 if self.subsec_original.is_none() => self.subsec_original = as_str(f),
                0xA431 if self.body_serial.is_none() => self.body_serial = as_str(f),
                0x829A if self.exposure_s.is_none() => self.exposure_s = as_rat(f),
                0x829D if self.f_number.is_none() => self.f_number = as_rat(f),
                0x8827 if self.iso.is_none() => {
                    self.iso = f.value.get_uint(0).filter(|&v| v > 0).map(|v| v as f32);
                }
                0x9204 if self.exposure_bias_ev.is_none() => self.exposure_bias_ev = as_srat(f),
                0x920A if self.focal_mm.is_none() => self.focal_mm = as_rat(f),
                0xA402 if self.exposure_mode.is_none() => {
                    self.exposure_mode = f.value.get_uint(0).and_then(|v| u16::try_from(v).ok());
                }
                _ => {}
            }
        }
    }

    fn into_capture_info(self) -> Option<CaptureInfo> {
        let dt = self.date_original.as_deref()?;
        let t_ms = parse_capture_timestamp_ms(dt, self.subsec_original.as_deref())?;
        let body_hash = hash_camera_body(
            self.body_serial.as_deref(),
            self.make.as_deref(),
            self.model.as_deref(),
        );
        Some(CaptureInfo {
            t_ms,
            body_hash,
            exposure_s: self.exposure_s,
            f_number: self.f_number,
            iso: self.iso,
            focal_mm: self.focal_mm,
            exposure_mode: self.exposure_mode,
            exposure_bias_ev: self.exposure_bias_ev,
        })
    }
}

/// Walks ISOBMFF boxes in `data` and invokes `visit(fourcc, payload)` for each valid box.
fn walk_isobmff_boxes<'a>(data: &'a [u8], mut visit: impl FnMut([u8; 4], &'a [u8])) {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let fourcc = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (box_size, header_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let sz64 = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
            let Ok(sz) = usize::try_from(sz64) else {
                break;
            };
            (sz, 16)
        } else if size32 == 0 {
            (data.len() - pos, 8)
        } else {
            (size32, 8)
        };

        if box_size < header_len || pos.checked_add(box_size).is_none_or(|end| end > data.len()) {
            break;
        }
        visit(fourcc, &data[pos + header_len..pos + box_size]);
        pos += box_size;
    }
}

/// Extracts Canon CR3 TIFF EXIF blocks (`moov -> uuid(CANON_CR3_META_UUID) -> CMT1 / CMT2`)
/// directly from the file header bytes without decoding any image data.
pub(crate) fn extract_cr3_exif_from_header(data: &[u8]) -> Option<CaptureInfo> {
    let mut fields = RawExifFields::default();
    let reader = exif::Reader::new();

    walk_isobmff_boxes(data, |fourcc, payload| {
        if &fourcc != b"moov" {
            return;
        }
        walk_isobmff_boxes(payload, |sub_cc, sub_payload| {
            if &sub_cc != b"uuid" || sub_payload.len() < 16 {
                return;
            }
            if sub_payload[0..16] != CANON_CR3_META_UUID {
                return;
            }
            walk_isobmff_boxes(&sub_payload[16..], |cmt_cc, cmt_payload| {
                if &cmt_cc == b"CMT1"
                    && let Ok(parsed) = reader.read_raw(cmt_payload.to_vec())
                {
                    fields.absorb(&parsed);
                } else if &cmt_cc == b"CMT2"
                    && let Ok(parsed) = reader.read_raw(cmt_payload.to_vec())
                {
                    fields.absorb_by_tag_number(&parsed);
                }
            });
        });
    });

    fields.into_capture_info()
}

/// Fast numeric EXIF extraction for local photo files (supports standard JPEG/TIFF/WebP,
/// TIFF-based RAWs, Fuji RAF, and Canon CR3 via ISOBMFF `CMT1`/`CMT2`).
pub fn read_local_capture_info(path: &Path) -> Option<CaptureInfo> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    // Fast path for Canon CR3 ISOBMFF container
    if ext == "cr3"
        && let Ok(mut file) = File::open(path)
        && let Some(head) = read_up_to(&mut file, CR3_HEADER_READ_BYTES)
        && let Some(cap) = extract_cr3_exif_from_header(&head)
    {
        return Some(cap);
    }

    let mut fields = RawExifFields::default();
    if let Ok(file) = File::open(path) {
        let mut reader = BufReader::new(file);
        if let Ok(exif_data) = exif::Reader::new().read_from_container(&mut reader) {
            fields.absorb(&exif_data);
        }
    }

    // Fallback to embedded JPEG EXIF for RAW containers that kamadak-exif doesn't parse directly
    if fields.date_original.is_none()
        && matches!(classify_extension(&ext), Some(MediaKind::Raw))
        && let Some(embedded) = extract_embedded_jpeg(path)
    {
        let mut cursor = Cursor::new(embedded.as_slice());
        if let Ok(exif_data) = exif::Reader::new().read_from_container(&mut cursor) {
            fields.absorb(&exif_data);
        }
    }

    fields.into_capture_info()
}

/// Parses Immich EXIF `exposureMode` whether serialized as an EXIF numeric code (`0`/`1`/`2`)
/// or a human-readable ExifTool label (`"Auto"`, `"Manual"`, `"Auto bracket"`).
fn parse_immich_exposure_mode(v: &serde_json::Value) -> Option<u16> {
    if let Some(n) = v.as_u64() {
        return u16::try_from(n).ok();
    }
    let s = v.as_str()?.trim();
    if let Ok(n) = s.parse::<u16>() {
        return Some(n);
    }
    let lower = s.to_ascii_lowercase();
    if lower.contains("bracket") {
        Some(EXIF_EXPOSURE_MODE_AUTO_BRACKET)
    } else if lower.contains("manual") {
        Some(1)
    } else if lower.contains("auto") {
        Some(0)
    } else {
        None
    }
}

/// Maps server-extracted Immich EXIF metadata directly into `CaptureInfo` (zero extra HTTP calls).
pub fn capture_from_immich_asset(asset: &ImmichAsset) -> Option<CaptureInfo> {
    let exif = asset.exif_info.as_ref();
    let dt = exif
        .and_then(|e| e.date_time_original.as_deref())
        .or(asset.file_created_at.as_deref())?;
    let t_ms = parse_capture_timestamp_ms(dt, None)?;

    let body_hash = hash_camera_body(
        None,
        exif.and_then(|e| e.make.as_deref()),
        exif.and_then(|e| e.model.as_deref()),
    );

    Some(CaptureInfo {
        t_ms,
        body_hash,
        exposure_s: exif
            .and_then(|e| e.exposure_time.as_deref())
            .and_then(parse_exposure_str),
        f_number: exif
            .and_then(|e| e.f_number)
            .map(|v| v as f32)
            .filter(|&v| v > 0.0 && v.is_finite()),
        iso: exif
            .and_then(|e| e.iso)
            .filter(|&v| v > 0)
            .map(|v| v as f32),
        focal_mm: exif
            .and_then(|e| e.focal_length)
            .map(|v| v as f32)
            .filter(|&v| v > 0.0 && v.is_finite()),
        exposure_mode: exif
            .and_then(|e| e.exposure_mode.as_ref())
            .and_then(parse_immich_exposure_mode),
        exposure_bias_ev: exif
            .and_then(|e| e.exposure_bias)
            .map(|v| v as f32)
            .filter(|v| v.is_finite()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exif_and_rfc3339_timestamps_with_subseconds() {
        let base = parse_capture_timestamp_ms("2026:11:30 14:35:12", None).unwrap();
        let sub1 = parse_capture_timestamp_ms("2026:11:30 14:35:12", Some("5")).unwrap();
        let sub2 = parse_capture_timestamp_ms("2026:11:30 14:35:12", Some("34")).unwrap();
        let sub3 = parse_capture_timestamp_ms("2026-11-30T14:35:12.349Z", None).unwrap();
        let tz_plus = parse_capture_timestamp_ms("2026-11-30T16:35:12.349+02:00", None).unwrap();
        let tz_minus = parse_capture_timestamp_ms("2026-11-30T09:35:12.349-05:00", None).unwrap();
        let tz_compact = parse_capture_timestamp_ms("2026-11-30T15:05:12.349+0030", None).unwrap();
        assert_eq!(sub1 - base, 500);
        assert_eq!(sub2 - base, 340);
        assert_eq!(sub3 - base, 349);
        assert_eq!(tz_plus, sub3);
        assert_eq!(tz_minus, sub3);
        assert_eq!(tz_compact, sub3);

        let tag_id = format_series_tag_id(sub2, 0x1234_a3f9);
        assert_eq!(tag_id, "20261130-143512-340-a3f9");
    }

    #[test]
    fn handles_manual_lenses_without_nan_in_ev_calculations() {
        let manual_dark = CaptureInfo {
            t_ms: 0,
            body_hash: 1,
            exposure_s: Some(1.0 / 250.0),
            f_number: None,
            iso: Some(100.0),
            focal_mm: None,
            exposure_mode: None,
            exposure_bias_ev: None,
        };
        let manual_bright = CaptureInfo {
            t_ms: 400,
            body_hash: 1,
            exposure_s: Some(1.0 / 62.5),
            f_number: None,
            iso: Some(100.0),
            focal_mm: None,
            exposure_mode: None,
            exposure_bias_ev: None,
        };
        assert_eq!(manual_dark.ev100(), None);
        let diff = manual_dark.relative_ev_diff(&manual_bright).unwrap();
        assert!((diff - 2.0).abs() < 0.05, "expected +2 EV diff, got {diff}");
    }

    #[test]
    fn extracts_cr3_cmt1_and_cmt2_exif_boxes() {
        // Minimal valid little-endian TIFF block for CMT1 (Make = "Canon\0")
        let mut cmt1 = Vec::new();
        cmt1.extend_from_slice(b"II");
        cmt1.extend_from_slice(&42u16.to_le_bytes());
        cmt1.extend_from_slice(&8u32.to_le_bytes());
        cmt1.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
        cmt1.extend_from_slice(&0x010Fu16.to_le_bytes()); // Make
        cmt1.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        cmt1.extend_from_slice(&6u32.to_le_bytes()); // "Canon\0"
        cmt1.extend_from_slice(&26u32.to_le_bytes()); // offset 8+2+12+4 = 26
        cmt1.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        cmt1.extend_from_slice(b"Canon\0");

        // Minimal TIFF block for CMT2 (DateTimeOriginal = "2026:11:30 10:20:30\0")
        let dt = b"2026:11:30 10:20:30\0";
        let mut cmt2 = Vec::new();
        cmt2.extend_from_slice(b"II");
        cmt2.extend_from_slice(&42u16.to_le_bytes());
        cmt2.extend_from_slice(&8u32.to_le_bytes());
        cmt2.extend_from_slice(&1u16.to_le_bytes());
        cmt2.extend_from_slice(&0x9003u16.to_le_bytes()); // DateTimeOriginal
        cmt2.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        cmt2.extend_from_slice(&(dt.len() as u32).to_le_bytes());
        cmt2.extend_from_slice(&26u32.to_le_bytes());
        cmt2.extend_from_slice(&0u32.to_le_bytes());
        cmt2.extend_from_slice(dt);

        let wrap_box = |fourcc: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(fourcc);
            out.extend_from_slice(body);
            out
        };

        let mut uuid_body = CANON_CR3_META_UUID.to_vec();
        uuid_body.extend_from_slice(&wrap_box(b"CMT1", &cmt1));
        uuid_body.extend_from_slice(&wrap_box(b"CMT2", &cmt2));
        let moov = wrap_box(b"moov", &wrap_box(b"uuid", &uuid_body));
        let mut cr3 = wrap_box(b"ftyp", b"crx \x00\x00\x00\x01");
        cr3.extend_from_slice(&moov);

        let cap = extract_cr3_exif_from_header(&cr3).expect("CR3 EXIF parsed");
        assert_eq!(
            cap.t_ms,
            parse_capture_timestamp_ms("2026:11:30 10:20:30", None).unwrap()
        );
        assert_eq!(cap.body_hash, hash_camera_body(None, Some("Canon"), None));
    }

    #[test]
    fn extracts_exposure_mode_and_bias_in_cr3_and_applies_bias_fallback() {
        // CMT2 with DateTimeOriginal + ExposureBiasValue (-2/1 SRATIONAL) + ExposureMode (2 = AutoBracket)
        let dt = b"2026:11:30 10:20:30\0";
        let mut cmt2 = Vec::new();
        cmt2.extend_from_slice(b"II");
        cmt2.extend_from_slice(&42u16.to_le_bytes());
        cmt2.extend_from_slice(&8u32.to_le_bytes());
        cmt2.extend_from_slice(&3u16.to_le_bytes()); // 3 entries -> payload starts at 8 + 2 + 3*12 + 4 = 50
        let dt_off: u32 = 50;
        let bias_off: u32 = dt_off + dt.len() as u32;

        // Entry 1: DateTimeOriginal (0x9003, ASCII)
        cmt2.extend_from_slice(&0x9003u16.to_le_bytes());
        cmt2.extend_from_slice(&2u16.to_le_bytes());
        cmt2.extend_from_slice(&(dt.len() as u32).to_le_bytes());
        cmt2.extend_from_slice(&dt_off.to_le_bytes());

        // Entry 2: ExposureBiasValue (0x9204, SRATIONAL = type 10)
        cmt2.extend_from_slice(&0x9204u16.to_le_bytes());
        cmt2.extend_from_slice(&10u16.to_le_bytes());
        cmt2.extend_from_slice(&1u32.to_le_bytes());
        cmt2.extend_from_slice(&bias_off.to_le_bytes());

        // Entry 3: ExposureMode (0xA402, SHORT = type 3, inline value 2 = AutoBracket)
        cmt2.extend_from_slice(&0xA402u16.to_le_bytes());
        cmt2.extend_from_slice(&3u16.to_le_bytes());
        cmt2.extend_from_slice(&1u32.to_le_bytes());
        cmt2.extend_from_slice(&2u16.to_le_bytes());
        cmt2.extend_from_slice(&0u16.to_le_bytes());

        cmt2.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        cmt2.extend_from_slice(dt);
        cmt2.extend_from_slice(&(-2i32).to_le_bytes());
        cmt2.extend_from_slice(&1i32.to_le_bytes());

        let wrap_box = |fourcc: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(fourcc);
            out.extend_from_slice(body);
            out
        };

        let mut uuid_body = CANON_CR3_META_UUID.to_vec();
        uuid_body.extend_from_slice(&wrap_box(b"CMT2", &cmt2));
        let moov = wrap_box(b"moov", &wrap_box(b"uuid", &uuid_body));
        let mut cr3 = wrap_box(b"ftyp", b"crx \x00\x00\x00\x01");
        cr3.extend_from_slice(&moov);

        let dark = extract_cr3_exif_from_header(&cr3).expect("CR3 EXIF parsed");
        assert!(dark.is_auto_bracket());
        assert_eq!(dark.exposure_mode, Some(EXIF_EXPOSURE_MODE_AUTO_BRACKET));
        assert_eq!(dark.exposure_bias_ev, Some(-2.0));

        // Bias fallback when shutter/ISO are unavailable: brighter (+2 EV bias) has lower EV100 (-4 diff vs -2)
        let bright = CaptureInfo {
            exposure_bias_ev: Some(2.0),
            ..dark
        };
        assert_eq!(bright.relative_ev_diff(&dark), Some(-4.0));
        assert_eq!(dark.relative_ev_diff(&bright), Some(4.0));

        // APEX rounding & mild zoom-creep tolerance on lens settings
        let a = CaptureInfo {
            f_number: Some(8.0),
            focal_mm: Some(200.0),
            ..dark
        };
        let b = CaptureInfo {
            f_number: Some(8.1),
            focal_mm: Some(203.0),
            ..dark
        };
        assert!(a.same_lens_settings(&b));
        let zoomed = CaptureInfo {
            f_number: Some(8.0),
            focal_mm: Some(250.0),
            ..dark
        };
        assert!(!a.same_lens_settings(&zoomed));
    }

    #[test]
    fn immich_exif_maps_exposure_mode_and_bias_into_capture_info() {
        let asset = ImmichAsset {
            id: "00000000-0000-4000-8000-000000000001".to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: "DSC0001.ARW".to_string(),
            file_modified_at: None,
            file_created_at: Some("2026-11-30T10:20:30Z".to_string()),
            created_at: None,
            is_trashed: false,
            owner_id: "owner".to_string(),
            visibility: None,
            exif_info: Some(crate::integration::immich::ImmichExifInfo {
                make: Some("SONY".to_string()),
                model: Some("ILCE-7M4".to_string()),
                f_number: Some(8.0),
                exposure_time: Some("1/125".to_string()),
                iso: Some(100),
                focal_length: Some(35.0),
                date_time_original: Some("2026-11-30T10:20:30+00:00".to_string()),
                exposure_bias: Some(-2.0),
                exposure_mode: Some(serde_json::json!("Auto bracket")),
                ..Default::default()
            }),
        };
        let cap = capture_from_immich_asset(&asset).expect("immich capture parsed");
        assert!(cap.is_auto_bracket());
        assert_eq!(cap.exposure_mode, Some(EXIF_EXPOSURE_MODE_AUTO_BRACKET));
        assert_eq!(cap.exposure_bias_ev, Some(-2.0));

        // Numeric EXIF exposure mode is also supported
        assert_eq!(parse_immich_exposure_mode(&serde_json::json!(2)), Some(2));
        assert_eq!(parse_immich_exposure_mode(&serde_json::json!("1")), Some(1));
        assert_eq!(
            parse_immich_exposure_mode(&serde_json::json!("Auto")),
            Some(0)
        );
    }
}
