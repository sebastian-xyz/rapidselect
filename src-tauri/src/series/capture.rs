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

fn format_timestamp_prefix(t_ms: i64) -> String {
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

    format!("{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}-{ms:03}")
}

/// Formats a stable `YYYYMMDD-HHMMSS-mmm-<4hex>` identifier for `series:<kind>:<id>` tags.
pub fn format_series_tag_id(t_ms: i64, body_hash: u64) -> String {
    format!(
        "{}-{:04x}",
        format_timestamp_prefix(t_ms),
        (body_hash & 0xffff) as u16
    )
}

/// Formats a collision-resistant 128-bit `YYYYMMDD-HHMMSS-mmm-<32hex>` identifier using two
/// domain-separated 64-bit FNV-1a hashes over `kind_seg`, sorted deduplicated normalized
/// `member_paths`, and `t_ms`. Contains only `[0-9a-f-]` (valid for `parse_series_tag`).
pub fn format_series_tag_id_v2(kind_seg: &str, t_ms: i64, member_paths: &[&str]) -> String {
    let mut normalized: Vec<String> = member_paths
        .iter()
        .map(|p| p.trim().replace('\\', "/"))
        .collect();
    normalized.sort();
    normalized.dedup();

    let hash_with_domain = |domain: &[u8]| -> u64 {
        let mut buf = Vec::new();
        buf.extend_from_slice(domain);
        buf.extend_from_slice(kind_seg.as_bytes());
        buf.push(0);
        for p in &normalized {
            buf.extend_from_slice(p.as_bytes());
            buf.push(0);
        }
        buf.extend_from_slice(&t_ms.to_le_bytes());
        fnv1a_64(&buf)
    };

    let h1 = hash_with_domain(b"v2a\0");
    let h2 = hash_with_domain(b"v2b\0");
    format!("{}-{h1:016x}{h2:016x}", format_timestamp_prefix(t_ms))
}

/// Returns whether `year` is a Gregorian leap year.
pub fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Returns the exact number of calendar days in `(year, month)` under the proleptic Gregorian
/// calendar, or `None` if `month` is outside `1..=12`.
pub fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

fn parse_ascii_digits(s: &str, expected_len: usize) -> Option<i64> {
    if s.len() != expected_len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

fn parse_date_ymd(s: &str, sep: u8) -> Option<(i64, i64, i64)> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != sep || b[7] != sep {
        return None;
    }
    let year = parse_ascii_digits(&s[0..4], 4)?;
    let month = parse_ascii_digits(&s[5..7], 2)?;
    let day = parse_ascii_digits(&s[8..10], 2)?;
    let max_day = i64::from(days_in_month(year, u32::try_from(month).ok()?)?);
    if !(1..=max_day).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

fn civil_to_days_since_epoch(year: i64, month: i64, day: i64) -> i64 {
    // Howard Hinnant's days-from-civil algorithm (accurate across Gregorian leap years)
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Strictly parses optional fractional seconds (`.5` -> 500ms, `.34` -> 340ms, `.349` -> 349ms)
/// followed by an optional RFC 3339 / ISO 8601 timezone offset (`Z`, `z`, `+HH:MM`, `-HH:MM`,
/// `+HHMM`, `-HHMM`, `+HH`, `-HH`), rejecting malformed offsets or trailing garbage.
fn parse_tail_ms_and_tz(tail: &str) -> Option<(i64, i64)> {
    if !tail.is_ascii() {
        return None;
    }
    let (ms, tz_part) = if let Some(rest) = tail.strip_prefix('.') {
        let frac_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        (parse_subsec_ms(&rest[..frac_len]), &rest[frac_len..])
    } else {
        (0, tail)
    };

    let tz_offset_secs = match tz_part {
        "" | "Z" | "z" => 0,
        _ => {
            let (sign, rest) = if let Some(r) = tz_part.strip_prefix('+') {
                (1i64, r)
            } else {
                let r = tz_part.strip_prefix('-')?;
                (-1i64, r)
            };
            let (h, m) = if rest.len() == 5 && rest.as_bytes()[2] == b':' {
                (
                    parse_ascii_digits(&rest[0..2], 2)?,
                    parse_ascii_digits(&rest[3..5], 2)?,
                )
            } else if rest.len() == 4 {
                (
                    parse_ascii_digits(&rest[0..2], 2)?,
                    parse_ascii_digits(&rest[2..4], 2)?,
                )
            } else if rest.len() == 2 {
                (parse_ascii_digits(rest, 2)?, 0)
            } else {
                return None;
            };
            if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
                return None;
            }
            sign * (h * 3_600 + m * 60)
        }
    };

    Some((ms, tz_offset_secs))
}

/// Strictly parses an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff][Z|±HH:MM]`) or date-only
/// ISO string (`YYYY-MM-DD`) into Unix epoch milliseconds. Rejects invalid Gregorian dates,
/// out-of-range times/offsets, wrong separators, and trailing garbage (RS-045).
pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let s = input.trim();
    if !s.is_ascii() {
        return None;
    }
    if s.len() == 10 {
        let (year, month, day) = parse_date_ymd(s, b'-')?;
        return civil_to_days_since_epoch(year, month, day).checked_mul(86_400_000);
    }
    if s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    if !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (year, month, day) = parse_date_ymd(&s[0..10], b'-')?;
    let hour = parse_ascii_digits(&s[11..13], 2)?;
    let min = parse_ascii_digits(&s[14..16], 2)?;
    let sec = parse_ascii_digits(&s[17..19], 2)?;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let (ms, tz_offset_secs) = parse_tail_ms_and_tz(&s[19..])?;
    let days = civil_to_days_since_epoch(year, month, day);
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?
        .checked_sub(tz_offset_secs)?;
    total_secs.checked_mul(1_000)?.checked_add(ms)
}

/// Parses EXIF (`YYYY:MM:DD HH:MM:SS`) or RFC 3339 (`YYYY-MM-DDTHH:MM:SS.SSS...`) timestamps
/// plus optional EXIF `SubSecTimeOriginal` into Unix epoch milliseconds with strict calendar,
/// time, separator, and timezone validation (RS-045).
pub fn parse_capture_timestamp_ms(datetime: &str, subsec: Option<&str>) -> Option<i64> {
    let s = datetime.trim().trim_matches('"');
    if !s.is_ascii() || s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    let (date_sep, dt_sep_ok) = if b[4] == b':' && b[7] == b':' {
        (b':', matches!(b[10], b' ' | b'T'))
    } else if b[4] == b'-' && b[7] == b'-' {
        (b'-', matches!(b[10], b'T' | b't' | b' '))
    } else {
        return None;
    };
    if !dt_sep_ok || b[13] != b':' || b[16] != b':' {
        return None;
    }

    let (year, month, day) = parse_date_ymd(&s[0..10], date_sep)?;
    let hour = parse_ascii_digits(&s[11..13], 2)?;
    let min = parse_ascii_digits(&s[14..16], 2)?;
    let sec = parse_ascii_digits(&s[17..19], 2)?;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let (inline_ms, tz_offset_secs) = parse_tail_ms_and_tz(&s[19..])?;
    let ms = if let Some(raw_sub) = subsec
        .map(|v| v.trim().trim_matches('"'))
        .filter(|v| !v.is_empty())
    {
        parse_subsec_ms(raw_sub)
    } else {
        inline_ms
    };

    let days = civil_to_days_since_epoch(year, month, day);
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?
        .checked_sub(tz_offset_secs)?;
    total_secs.checked_mul(1_000)?.checked_add(ms)
}

/// Parses a trailing RFC 3339 / ISO 8601 timezone offset (`Z`, `+HH:MM`, `-HH:MM`, `+HHMM`,
/// `-HHMM`, `+HH`, `-HH`) after any optional fractional seconds and returns the offset in
/// seconds east of UTC (subtract from local wall time to obtain UTC).
pub fn parse_tz_offset_secs(tail: &str) -> i64 {
    parse_tail_ms_and_tz(tail.trim())
        .map(|(_, tz)| tz)
        .unwrap_or(0)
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
///
/// Prefers `asset.file_created_at` (Immich v2.5.0's authoritative TZ-normalized capture timestamp),
/// falling back to `exif_info.date_time_original`, `file_modified_at`, and `created_at` (RS-045).
pub fn capture_from_immich_asset(asset: &ImmichAsset) -> Option<CaptureInfo> {
    let exif = asset.exif_info.as_ref();
    let t_ms = asset
        .file_created_at
        .as_deref()
        .and_then(parse_rfc3339_ms)
        .or_else(|| {
            exif.and_then(|e| e.date_time_original.as_deref())
                .and_then(|dt| parse_capture_timestamp_ms(dt, None))
        })
        .or_else(|| asset.file_modified_at.as_deref().and_then(parse_rfc3339_ms))
        .or_else(|| asset.created_at.as_deref().and_then(parse_rfc3339_ms))?;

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
            original_path: None,
            file_modified_at: None,
            file_created_at: Some("2026-11-30T10:20:30Z".to_string()),
            local_date_time: None,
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

    #[test]
    fn realistic_immich_v2_5_exif_dto_classifies_3_shot_hdr_without_aeb_fields() {
        use crate::series::classify::{SeriesKind, classify_series};
        use crate::series::cluster::RawSeries;
        use crate::series::config::SeriesConfig;
        use crate::series::distance::SeriesItem;

        // Realistic Immich v2.5.0 ExifResponseDto JSON: omits exposureMode and exposureBias.
        let make_asset_json = |id: &str, name: &str, ts: &str, shutter: &str| {
            serde_json::json!({
                "id": id,
                "type": "IMAGE",
                "originalFileName": name,
                "originalPath": format!("/library/{name}"),
                "fileCreatedAt": ts,
                "localDateTime": ts,
                "fileModifiedAt": ts,
                "createdAt": ts,
                "isTrashed": false,
                "ownerId": "owner-1",
                "visibility": "timeline",
                "exifInfo": {
                    "make": "SONY",
                    "model": "ILCE-7M4",
                    "exifImageWidth": 7008,
                    "exifImageHeight": 4672,
                    "fileSizeInByte": 38500000,
                    "orientation": "1",
                    "dateTimeOriginal": ts,
                    "modifyDate": ts,
                    "timeZone": "UTC+0",
                    "lensModel": "FE 35mm F1.4 GM",
                    "fNumber": 8.0,
                    "focalLength": 35.0,
                    "iso": 100,
                    "exposureTime": shutter,
                    "latitude": null,
                    "longitude": null,
                    "city": null,
                    "state": null,
                    "country": null,
                    "description": "",
                    "projectionType": null,
                    "rating": null
                }
            })
        };

        let raw_assets = [
            make_asset_json(
                "11111111-1111-4111-8111-111111111111",
                "DSC0010.ARW",
                "2026-11-30T10:20:30.100Z",
                "1/500",
            ),
            make_asset_json(
                "22222222-2222-4222-8222-222222222222",
                "DSC0011.ARW",
                "2026-11-30T10:20:30.600Z",
                "1/125",
            ),
            make_asset_json(
                "33333333-3333-4333-8333-333333333333",
                "DSC0012.ARW",
                "2026-11-30T10:20:31.100Z",
                "1/30",
            ),
        ];

        let mut caps = Vec::new();
        let mut items = Vec::new();
        for (idx, val) in raw_assets.into_iter().enumerate() {
            let asset: ImmichAsset = serde_json::from_value(val).unwrap();
            let cap = capture_from_immich_asset(&asset).expect("capture parsed");
            assert_eq!(cap.exposure_mode, None);
            assert_eq!(cap.exposure_bias_ev, None);
            assert!(
                !cap.is_auto_bracket(),
                "missing exposureMode must never falsely set is_auto_bracket()"
            );
            caps.push(cap);
            let mut thumb = Box::new([0u8; crate::series::fft64::THUMB_PIXELS]);
            for y in 0..crate::series::fft64::THUMB_DIM {
                for x in 0..crate::series::fft64::THUMB_DIM {
                    let base = ((x * 5 + y * 3) % 40) as u8;
                    thumb[y * crate::series::fft64::THUMB_DIM + x] =
                        base.saturating_add((idx as u8) * 50 + 20);
                }
            }
            let feat = std::sync::Arc::new(crate::series::features::ImageFeatures {
                source: crate::series::features::FeatureSource::Preview,
                thumb,
                portrait: false,
                hist: [0.0; 64],
                mean_luma: 40.0 + (idx as f32) * 70.0,
                sharp: None,
            });
            items.push(SeriesItem {
                shot_id: format!("immich://{}", asset.id),
                primary_path: format!("immich://{}", asset.id),
                preview_path: format!("immich://{}", asset.id),
                stem: format!("DSC001{idx}"),
                cap,
                feat: Some(feat),
                size_bytes: 38_500_000,
                modified_ms: cap.t_ms,
                companion_version: None,
                confirmed_tags: Vec::new(),
            });
        }

        // EV differences derived purely from exposureTime/fNumber/iso (~2 EV steps across 1/500, 1/125, 1/30)
        let ev_mid_vs_dark = caps[1].relative_ev_diff(&caps[0]).unwrap();
        let ev_bright_vs_dark = caps[2].relative_ev_diff(&caps[0]).unwrap();
        assert!((ev_mid_vs_dark + 2.0).abs() < 0.1, "got {ev_mid_vs_dark}");
        assert!(
            (ev_bright_vs_dark + 4.06).abs() < 0.15,
            "got {ev_bright_vs_dark}"
        );

        let raw_series = RawSeries {
            members: vec![0, 1, 2],
            outliers: Vec::new(),
        };
        let (kind, conf) = classify_series(&items, &raw_series, &SeriesConfig::default(), None);
        assert_eq!(kind, SeriesKind::Hdr);
        assert!(conf >= 0.7, "expected high HDR confidence, got {conf}");
    }

    #[test]
    fn strict_rfc3339_and_capture_timestamps_reject_invalid_dates_times_and_offsets() {
        // Fractional second precision
        let base = parse_rfc3339_ms("2026-11-30T14:35:12Z").unwrap();
        assert_eq!(
            parse_rfc3339_ms("2026-11-30T14:35:12.5Z").unwrap() - base,
            500
        );
        assert_eq!(
            parse_rfc3339_ms("2026-11-30T14:35:12.34Z").unwrap() - base,
            340
        );
        assert_eq!(
            parse_rfc3339_ms("2026-11-30T14:35:12.349Z").unwrap() - base,
            349
        );
        assert_eq!(
            parse_rfc3339_ms("2026-11-30T14:35:12.349999Z").unwrap() - base,
            349
        );

        // Leap year validation: 2024-02-29 is valid, 2026-02-29 is invalid
        assert!(parse_rfc3339_ms("2024-02-29T12:00:00Z").is_some());
        assert_eq!(parse_rfc3339_ms("2026-02-29T12:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("1900-02-29T12:00:00Z"), None);
        assert!(parse_rfc3339_ms("2000-02-29T12:00:00Z").is_some());

        // Invalid calendar dates
        assert_eq!(parse_rfc3339_ms("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-00-10T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-00T00:00:00Z"), None);

        // Invalid times, offsets, separators, and trailing garbage
        assert_eq!(parse_rfc3339_ms("2026-01-01T25:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T24:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:60:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:00:60Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:00:00+25:99"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:00:00+24:00"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:00:00+02:60"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:00:00.Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T10:00:00Zgarbage"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01X10:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026/01/01T10:00:00Z"), None);
        assert_eq!(
            parse_capture_timestamp_ms("2026:02:29 10:00:00", None),
            None
        );
        assert_eq!(
            parse_capture_timestamp_ms("2026:04:31 10:00:00", None),
            None
        );
        assert_eq!(
            parse_capture_timestamp_ms("2026:01:01 25:00:00", None),
            None
        );
    }

    #[test]
    fn capture_from_immich_asset_prefers_authoritative_file_created_at_over_exif() {
        let asset = ImmichAsset {
            id: "00000000-0000-4000-8000-000000000009".to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: "DSC0009.ARW".to_string(),
            original_path: None,
            file_modified_at: Some("2026-11-30T18:00:00.000Z".to_string()),
            file_created_at: Some("2026-11-30T10:20:30.250Z".to_string()),
            local_date_time: Some("2026-11-30T12:20:30.250Z".to_string()),
            created_at: Some("2026-12-01T00:00:00.000Z".to_string()),
            is_trashed: false,
            owner_id: "owner".to_string(),
            visibility: Some("timeline".to_string()),
            exif_info: Some(crate::integration::immich::ImmichExifInfo {
                // Deliberately different naive EXIF timestamp (e.g., before TZ normalization)
                date_time_original: Some("2026-11-30T12:20:30.000Z".to_string()),
                ..Default::default()
            }),
        };

        let cap = capture_from_immich_asset(&asset).unwrap();
        assert_eq!(
            cap.t_ms,
            parse_rfc3339_ms("2026-11-30T10:20:30.250Z").unwrap()
        );
    }

    #[test]
    fn format_series_tag_id_v2_distinguishes_member_sets_and_is_order_independent() {
        let t_ms = parse_rfc3339_ms("2026-11-30T14:35:12.340Z").unwrap();
        let body_hash = 0x1234_a3f9;
        assert_eq!(
            format_series_tag_id(t_ms, body_hash),
            format_series_tag_id(t_ms, body_hash)
        );

        let id_a = format_series_tag_id_v2("hdr", t_ms, &["/shoot/a1.ARW", "/shoot/a2.ARW"]);
        let id_b = format_series_tag_id_v2("hdr", t_ms, &["/shoot/b1.ARW", "/shoot/b2.ARW"]);
        assert_ne!(id_a, id_b, "distinct member sets at same t_ms must differ");

        let id_a_perm = format_series_tag_id_v2(
            "hdr",
            t_ms,
            &["/shoot/a2.ARW", "/shoot/a1.ARW", "/shoot/a1.ARW"],
        );
        assert_eq!(
            id_a, id_a_perm,
            "permuting or duplicating member_paths must produce identical v2 ID"
        );

        assert!(
            id_a.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        );
        assert!(crate::sidecar::parse_series_tag(&format!("series:hdr:{id_a}")).is_some());
        let suffix = id_a.rsplit('-').next().unwrap();
        assert_eq!(suffix.len(), 32);
    }
}
