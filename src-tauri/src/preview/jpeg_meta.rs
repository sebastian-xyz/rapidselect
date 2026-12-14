use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) const FAST_THUMB_HEADER_BYTES: usize = 128 * 1024;
pub(crate) const MAX_EMBEDDED_JPEG_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct JpegSpan {
    pub(crate) offset: u64,
    pub(crate) len: usize,
}

#[derive(Debug, Clone)]
pub struct ExtractedThumb {
    pub bytes: Vec<u8>,
    pub orientation: u16,
}

pub(crate) fn is_valid_jpeg_start(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 || bytes[2] != 0xFF {
        return false;
    }
    matches!(
        bytes[3],
        0xC0..=0xC4 | 0xDB | 0xDD | 0xE0..=0xEF | 0xFE
    )
}

pub(crate) fn read_u16(buf: &[u8], off: usize, le: bool) -> Option<u16> {
    let slice: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(if le {
        u16::from_le_bytes(slice)
    } else {
        u16::from_be_bytes(slice)
    })
}

pub(crate) fn read_u32(buf: &[u8], off: usize, le: bool) -> Option<u32> {
    let slice: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(if le {
        u32::from_le_bytes(slice)
    } else {
        u32::from_be_bytes(slice)
    })
}

pub(crate) fn read_range(file: &mut File, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len > MAX_EMBEDDED_JPEG_BYTES {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Safely reads an embedded JPEG span from `file`, validating the length cap and
/// 4-byte JPEG magic header BEFORE allocating the full buffer.
pub(crate) fn read_jpeg_span_checked(
    file: &mut File,
    offset: u64,
    len: usize,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let limit = max_bytes.min(MAX_EMBEDDED_JPEG_BYTES);
    if len < 4 || len > limit {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut magic4 = [0u8; 4];
    file.read_exact(&mut magic4).ok()?;
    if !is_valid_jpeg_start(&magic4) {
        return None;
    }
    let mut buf = vec![0u8; len];
    buf[..4].copy_from_slice(&magic4);
    file.read_exact(&mut buf[4..]).ok()?;
    Some(buf)
}

/// Reads up to `max_bytes` from `file`, looping over short reads (important on SMB/NFS/FUSE shares).
pub(crate) fn read_up_to(file: &mut File, max_bytes: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; max_bytes];
    let mut filled = 0;
    while filled < max_bytes {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    Some(buf)
}

/// Walks JPEG metadata segments (stopping at SOS/EOI) and invokes `visit(marker, payload_offset, payload)`.
/// Return `false` from `visit` to stop walking early.
fn for_each_jpeg_segment(data: &[u8], mut visit: impl FnMut(u8, usize, &[u8]) -> bool) {
    if data.len() < 16 || data[0] != 0xFF || data[1] != 0xD8 {
        return;
    }
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            break;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;

        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if matches!(marker, 0x00 | 0x01 | 0xD0..=0xD8) {
            continue;
        }
        if pos + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > data.len() {
            break;
        }

        let payload_off = pos + 2;
        let payload = &data[payload_off..pos + seg_len];
        if !visit(marker, payload_off, payload) {
            break;
        }
        pos += seg_len;
    }
}

pub(crate) struct TiffHeader {
    pub(crate) le: bool,
    pub(crate) ifd0_off: usize,
}

pub(crate) fn parse_tiff_header(tiff: &[u8]) -> Option<TiffHeader> {
    if tiff.len() < 12 {
        return None;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if read_u16(tiff, 2, le)? != 42 {
        return None;
    }
    let ifd0_off = read_u32(tiff, 4, le)? as usize;
    Some(TiffHeader { le, ifd0_off })
}

pub(crate) struct IfdBounds {
    pub(crate) entries_start: usize,
    pub(crate) count: usize,
    pub(crate) entries_end: usize,
}

pub(crate) fn parse_ifd_bounds(tiff: &[u8], ifd_off: usize, le: bool) -> Option<IfdBounds> {
    if ifd_off.checked_add(2).is_none_or(|end| end > tiff.len()) {
        return None;
    }
    let count = read_u16(tiff, ifd_off, le)? as usize;
    let entries_start = ifd_off + 2;
    let entries_end = count
        .checked_mul(12)
        .and_then(|b| entries_start.checked_add(b))?;
    if entries_end > tiff.len() {
        return None;
    }
    Some(IfdBounds {
        entries_start,
        count,
        entries_end,
    })
}

fn read_orientation_from_ifd(tiff: &[u8], bounds: &IfdBounds, le: bool) -> Option<u16> {
    for i in 0..bounds.count {
        let e = bounds.entries_start + i * 12;
        if read_u16(tiff, e, le)? == 0x0112 {
            let val = read_u16(tiff, e + 8, le).unwrap_or(1);
            if (1..=8).contains(&val) {
                return Some(val);
            }
        }
    }
    None
}

pub(crate) fn parse_tiff_orientation(tiff: &[u8]) -> Option<u16> {
    let hdr = parse_tiff_header(tiff)?;
    let ifd0 = parse_ifd_bounds(tiff, hdr.ifd0_off, hdr.le)?;
    read_orientation_from_ifd(tiff, &ifd0, hdr.le)
}

/// Parses width and height from the first JPEG Start Of Frame (SOF) segment.
pub(crate) fn parse_jpeg_sof_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut dims = None;
    for_each_jpeg_segment(data, |marker, _off, payload| {
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && payload.len() >= 5 {
            let height = u16::from_be_bytes([payload[1], payload[2]]) as u32;
            let width = u16::from_be_bytes([payload[3], payload[4]]) as u32;
            if width > 0 && height > 0 {
                dims = Some((width, height));
                return false;
            }
        }
        true
    });
    dims
}

fn aspect_ratios_compatible(primary: (u32, u32), preview: (u32, u32)) -> bool {
    let (pw, ph) = (primary.0 as f64, primary.1 as f64);
    let (mw, mh) = (preview.0 as f64, preview.1 as f64);
    if pw <= 0.0 || ph <= 0.0 || mw <= 0.0 || mh <= 0.0 {
        return false;
    }
    let r_primary = pw / ph;
    let r_direct = mw / mh;
    let r_rotated = mh / mw;
    let rel_diff = |a: f64, b: f64| (a - b).abs() / a.max(b);
    rel_diff(r_primary, r_direct) <= 0.15 || rel_diff(r_primary, r_rotated) <= 0.15
}

/// Sub-millisecond extraction of the embedded EXIF thumbnail (IFD1) from a standard `.JPG`/`.JPEG` file.
/// Reads only the first 128 KB of the file and also returns the primary EXIF orientation.
pub fn extract_jpeg_exif_thumb(path: &Path) -> Option<ExtractedThumb> {
    let mut file = File::open(path).ok()?;
    let buf = read_up_to(&mut file, FAST_THUMB_HEADER_BYTES)?;
    extract_exif_thumb_from_jpeg_bytes(&buf)
}

/// Fast extraction of an embedded MPF (Multi-Picture Format, APP2 `MPF\0`) preview JPEG from a
/// camera `.JPG` file without decoding the full 24–60 MP primary image.
/// Returns the MPF preview JPEG bytes together with the primary EXIF orientation.
pub fn extract_jpeg_mpf_preview(path: &Path) -> Option<ExtractedThumb> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 64 {
        return None;
    }

    let head_len = file_len.min(FAST_THUMB_HEADER_BYTES as u64) as usize;
    let buf = read_up_to(&mut file, head_len)?;

    let primary_dims = parse_jpeg_sof_dimensions(&buf);
    let (span, orientation) = find_mpf_preview_span(&buf, file_len)?;
    let bytes = read_jpeg_span_checked(&mut file, span.offset, span.len, MAX_EMBEDDED_JPEG_BYTES)?;

    if let (Some(p_dims), Some(m_dims)) = (primary_dims, parse_jpeg_sof_dimensions(&bytes))
        && !aspect_ratios_compatible(p_dims, m_dims)
    {
        return None;
    }

    Some(ExtractedThumb { bytes, orientation })
}

fn find_mpf_preview_span(data: &[u8], file_len: u64) -> Option<(JpegSpan, u16)> {
    let mut orientation = 1u16;
    let mut best: Option<JpegSpan> = None;

    for_each_jpeg_segment(data, |marker, payload_off, payload| {
        if marker == 0xE1 && payload.len() > 12 && payload.starts_with(b"Exif\0\0") {
            if let Some(o) = parse_tiff_orientation(&payload[6..]) {
                orientation = o;
            }
        } else if marker == 0xE2 && payload.len() > 12 && payload.starts_with(b"MPF\0") {
            let tiff_base = (payload_off + 4) as u64;
            let tiff = &payload[4..];
            if let Some(span) = parse_mpf_best_preview(tiff, tiff_base, file_len) {
                best = Some(span);
            }
        }
        true
    });

    best.map(|s| (s, orientation))
}

fn parse_mpf_best_preview(tiff: &[u8], tiff_base: u64, file_len: u64) -> Option<JpegSpan> {
    let hdr = parse_tiff_header(tiff)?;
    let ifd = parse_ifd_bounds(tiff, hdr.ifd0_off, hdr.le)?;

    let mut num_images: usize = 0;
    let mut mp_entry_off: Option<usize> = None;
    let mut mp_entry_bytes: usize = 0;

    for i in 0..ifd.count {
        let e = ifd.entries_start + i * 12;
        let tag = read_u16(tiff, e, hdr.le)?;
        let cnt = read_u32(tiff, e + 4, hdr.le)? as usize;
        let val = read_u32(tiff, e + 8, hdr.le)? as usize;
        match tag {
            0xB001 => num_images = val.min(16),
            0xB002 => {
                mp_entry_off = Some(val);
                mp_entry_bytes = cnt;
            }
            _ => {}
        }
    }

    let entry_base = mp_entry_off?;
    if num_images < 2 || mp_entry_bytes < num_images.checked_mul(16)? {
        return None;
    }
    if entry_base
        .checked_add(num_images * 16)
        .is_none_or(|end| end > tiff.len())
    {
        return None;
    }

    // Prefer the smallest secondary MPF Large Thumbnail >= 20 KB (typically VGA/HD camera preview ~80-450 KB)
    let mut best_above: Option<JpegSpan> = None;
    let mut best_below: Option<JpegSpan> = None;

    for idx in 1..num_images {
        let off = entry_base + idx * 16;
        let attr = read_u32(tiff, off, hdr.le)?;
        // Per CIPA DC-007, accept only Large Thumbnail Class 1 (VGA) or Class 2 (Full HD).
        // Reject undefined/gain maps (0x0000_0000), multi-frame/disparity/panorama (0x0002_*), and primary (0x0003_0000).
        if !matches!(attr & 0x00FF_FFFF, 0x0001_0001 | 0x0001_0002) {
            continue;
        }
        let size = read_u32(tiff, off + 4, hdr.le)? as usize;
        let rel_off = read_u32(tiff, off + 8, hdr.le)? as u64;
        if rel_off == 0 || !(12_000..=2_500_000).contains(&size) {
            continue;
        }
        let Some(abs_off) = tiff_base.checked_add(rel_off) else {
            continue;
        };
        if abs_off
            .checked_add(size as u64)
            .is_none_or(|end| end > file_len)
        {
            continue;
        }
        let span = JpegSpan {
            offset: abs_off,
            len: size,
        };
        if size >= 20_000 {
            if best_above.is_none_or(|b| span.len < b.len) {
                best_above = Some(span);
            }
        } else if best_below.is_none_or(|b| span.len > b.len) {
            best_below = Some(span);
        }
    }

    best_above.or(best_below)
}

/// Parses a JPEG's APP1 ("Exif\0\0") segment to extract its IFD1 embedded thumbnail and IFD0 orientation.
pub fn extract_exif_thumb_from_jpeg_bytes(data: &[u8]) -> Option<ExtractedThumb> {
    let mut result = None;
    for_each_jpeg_segment(data, |marker, _off, payload| {
        if marker == 0xE1
            && payload.len() > 12
            && payload.starts_with(b"Exif\0\0")
            && let Some(thumb) = parse_exif_ifd1_thumb(&payload[6..])
        {
            result = Some(thumb);
            return false;
        }
        true
    });
    result
}

fn parse_exif_ifd1_thumb(tiff: &[u8]) -> Option<ExtractedThumb> {
    let hdr = parse_tiff_header(tiff)?;
    let ifd0 = parse_ifd_bounds(tiff, hdr.ifd0_off, hdr.le)?;
    if ifd0
        .entries_end
        .checked_add(4)
        .is_none_or(|end| end > tiff.len())
    {
        return None;
    }

    let orientation = read_orientation_from_ifd(tiff, &ifd0, hdr.le).unwrap_or(1);

    let ifd1_off = read_u32(tiff, ifd0.entries_end, hdr.le)? as usize;
    if ifd1_off == 0 {
        return None;
    }
    let ifd1 = parse_ifd_bounds(tiff, ifd1_off, hdr.le)?;

    let mut thumb_off = None;
    let mut thumb_len = None;
    for i in 0..ifd1.count {
        let e = ifd1.entries_start + i * 12;
        match read_u16(tiff, e, hdr.le)? {
            0x0201 => thumb_off = Some(read_u32(tiff, e + 8, hdr.le)? as usize),
            0x0202 => thumb_len = Some(read_u32(tiff, e + 8, hdr.le)? as usize),
            _ => {}
        }
    }

    let (off, len) = (thumb_off?, thumb_len?);
    if len < 2048 || off.saturating_add(len) > tiff.len() {
        return None;
    }
    let slice = &tiff[off..off + len];
    if !is_valid_jpeg_start(slice) {
        return None;
    }

    Some(ExtractedThumb {
        bytes: slice.to_vec(),
        orientation,
    })
}

#[cfg(test)]
pub(crate) fn make_fake_jpeg(payload_len: usize) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x4A, 0x46];
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00]);
    out.extend(std::iter::repeat_n(0x42u8, payload_len));
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn extracts_exif_ifd1_thumbnail_from_jpeg_header() {
        let thumb_jpeg = make_fake_jpeg(3000);

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());

        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&26u32.to_le_bytes());

        let thumb_off = 56u32;
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&thumb_off.to_le_bytes());

        tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(thumb_jpeg.len() as u32).to_le_bytes());

        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&thumb_jpeg);

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let seg_len = (2 + 6 + tiff.len()) as u16;
        jpg.extend_from_slice(&seg_len.to_be_bytes());
        jpg.extend_from_slice(b"Exif\0\0");
        jpg.extend_from_slice(&tiff);
        jpg.extend_from_slice(&[0xFF, 0xD9]);

        let extracted = extract_exif_thumb_from_jpeg_bytes(&jpg).expect("EXIF thumb extracted");
        assert_eq!(extracted.orientation, 6);
        assert_eq!(extracted.bytes, thumb_jpeg);
    }

    #[test]
    fn handles_malformed_huge_exif_offsets_without_panic() {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&u32::MAX.to_le_bytes());
        tiff.extend_from_slice(&[0u8; 32]);
        assert!(parse_exif_ifd1_thumb(&tiff).is_none());
    }

    #[test]
    fn extracts_mpf_preview_from_jpeg_header() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_mpf_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let jpg_path = dir.join("DSC0002.JPG");

        let preview = make_fake_jpeg(24_000);
        let mpf_tiff_len = 70usize;
        let app2_seg_len = (2 + 4 + mpf_tiff_len) as u16;
        let tiff_base = 10usize;
        let primary_body = [0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00, 0x11, 0xFF, 0xD9];
        let preview_abs_off = tiff_base + mpf_tiff_len + primary_body.len();
        let preview_rel_off = (preview_abs_off - tiff_base) as u32;

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0xB001u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&2u32.to_le_bytes());
        tiff.extend_from_slice(&0xB002u16.to_le_bytes());
        tiff.extend_from_slice(&7u16.to_le_bytes());
        tiff.extend_from_slice(&32u32.to_le_bytes());
        tiff.extend_from_slice(&38u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&[0u8; 16]);
        tiff.extend_from_slice(&0x0001_0002u32.to_le_bytes());
        tiff.extend_from_slice(&(preview.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&preview_rel_off.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), mpf_tiff_len);

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE2];
        jpg.extend_from_slice(&app2_seg_len.to_be_bytes());
        jpg.extend_from_slice(b"MPF\0");
        jpg.extend_from_slice(&tiff);
        jpg.extend_from_slice(&primary_body);
        assert_eq!(jpg.len(), preview_abs_off);
        jpg.extend_from_slice(&preview);

        fs::write(&jpg_path, &jpg).unwrap();

        let extracted = extract_jpeg_mpf_preview(&jpg_path).expect("MPF preview extracted");
        assert_eq!(extracted.orientation, 1);
        assert_eq!(extracted.bytes, preview);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_up_to_reads_exact_length_and_caps_at_max_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_read_up_to_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("sample.bin");
        fs::write(&file_path, b"0123456789").unwrap();

        let mut f = File::open(&file_path).unwrap();
        assert_eq!(read_up_to(&mut f, 64).unwrap(), b"0123456789");

        let mut f2 = File::open(&file_path).unwrap();
        assert_eq!(read_up_to(&mut f2, 4).unwrap(), b"0123");

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_fake_jpeg_with_sof(width: u16, height: u16, payload_len: usize) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x4A, 0x46];
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00]);
        out.extend(std::iter::repeat_n(0x42u8, payload_len));
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn build_mpf_jpeg(
        primary_sof: Option<(u16, u16)>,
        secondary_attr: u32,
        secondary_jpeg: &[u8],
    ) -> Vec<u8> {
        let mpf_tiff_len = 70usize;
        let app2_seg_len = (2 + 4 + mpf_tiff_len) as u16;
        let tiff_base = 10usize;

        let mut primary_tail = Vec::new();
        if let Some((w, h)) = primary_sof {
            primary_tail.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
            primary_tail.extend_from_slice(&h.to_be_bytes());
            primary_tail.extend_from_slice(&w.to_be_bytes());
            primary_tail.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        }
        primary_tail.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00, 0x11, 0xFF, 0xD9]);

        let preview_abs_off = tiff_base + mpf_tiff_len + primary_tail.len();
        let preview_rel_off = (preview_abs_off - tiff_base) as u32;

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0xB001u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&2u32.to_le_bytes());
        tiff.extend_from_slice(&0xB002u16.to_le_bytes());
        tiff.extend_from_slice(&7u16.to_le_bytes());
        tiff.extend_from_slice(&32u32.to_le_bytes());
        tiff.extend_from_slice(&38u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&[0u8; 16]);
        tiff.extend_from_slice(&secondary_attr.to_le_bytes());
        tiff.extend_from_slice(&(secondary_jpeg.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&preview_rel_off.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), mpf_tiff_len);

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE2];
        jpg.extend_from_slice(&app2_seg_len.to_be_bytes());
        jpg.extend_from_slice(b"MPF\0");
        jpg.extend_from_slice(&tiff);
        jpg.extend_from_slice(&primary_tail);
        assert_eq!(jpg.len(), preview_abs_off);
        jpg.extend_from_slice(secondary_jpeg);
        jpg
    }

    #[test]
    fn rejects_mpf_non_thumbnail_type_codes() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_mpf_type_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let secondary = make_fake_jpeg(24_000);
        for (name, attr) in [
            ("disparity.jpg", 0x0002_0002u32),
            ("undefined_gainmap.jpg", 0x0000_0000u32),
            ("primary_dup.jpg", 0x0003_0000u32),
        ] {
            let path = dir.join(name);
            let jpg = build_mpf_jpeg(Some((6000, 4000)), attr, &secondary);
            fs::write(&path, &jpg).unwrap();
            assert!(
                extract_jpeg_mpf_preview(&path).is_none(),
                "MPF type 0x{attr:08X} must be rejected"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_mpf_preview_with_mismatched_aspect_ratio_and_accepts_compatible() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_mpf_aspect_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        // Primary 6000x4000 (3:2) vs square 800x800 (1:1) -> rejected (>15% mismatch)
        let square_preview = make_fake_jpeg_with_sof(800, 800, 24_000);
        let bad_path = dir.join("mismatched.jpg");
        fs::write(
            &bad_path,
            build_mpf_jpeg(Some((6000, 4000)), 0x0001_0002, &square_preview),
        )
        .unwrap();
        assert!(extract_jpeg_mpf_preview(&bad_path).is_none());

        // Primary 6000x4000 (3:2) vs rotated 1080x1620 (2:3) -> accepted
        let rotated_preview = make_fake_jpeg_with_sof(1080, 1620, 24_000);
        let ok_path = dir.join("compatible_rotated.jpg");
        fs::write(
            &ok_path,
            build_mpf_jpeg(Some((6000, 4000)), 0x0001_0002, &rotated_preview),
        )
        .unwrap();
        let extracted =
            extract_jpeg_mpf_preview(&ok_path).expect("compatible rotated MPF preview accepted");
        assert_eq!(extracted.bytes, rotated_preview);

        let _ = fs::remove_dir_all(&dir);
    }
}
