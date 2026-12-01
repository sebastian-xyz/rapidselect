use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::preview::jpeg_meta::{
    ExtractedThumb, FAST_THUMB_HEADER_BYTES, JpegSpan, extract_exif_thumb_from_jpeg_bytes,
    is_valid_jpeg_start, read_range, read_u16, read_u32, read_up_to,
};

const MIN_GOOD_PREVIEW_BYTES: usize = 48 * 1024;
const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
const FAST_RAW_THUMB_SCAN_BYTES: usize = 512 * 1024;

fn parse_raf_jpeg_span(head: &[u8], file_len: usize) -> Option<JpegSpan> {
    if head.len() < 0x5C || !head.starts_with(b"FUJIFILMCCD-RAW ") {
        return None;
    }
    let offset = u32::from_be_bytes([head[0x54], head[0x55], head[0x56], head[0x57]]) as usize;
    let len = u32::from_be_bytes([head[0x58], head[0x59], head[0x5A], head[0x5B]]) as usize;
    if len > 1024 && offset.checked_add(len).is_some_and(|end| end <= file_len) {
        Some(JpegSpan { offset, len })
    } else {
        None
    }
}

/// Fast extraction of a compact thumbnail JPEG + primary IFD0 orientation from a RAW file
/// in a single file open (avoids decoding 24–60 MP full previews or opening the file twice).
/// `prefer_min_bytes`: e.g. 3_000 for filmstrip (instant ~160px–600px thumb), 25_000 for crisp grid tiles.
pub fn extract_raw_thumb_with_orientation(
    path: &Path,
    prefer_min_bytes: usize,
) -> Option<ExtractedThumb> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len() as usize;
    if file_len < 64 {
        return None;
    }

    let head = read_up_to(&mut file, 128)?;
    let head = head.as_slice();

    // 1. Fuji RAF: extract EXIF thumbnail + orientation directly from the first 128 KB of its embedded JPEG
    if let Some(raf) = parse_raf_jpeg_span(head, file_len) {
        if prefer_min_bytes <= 10_000 {
            let probe_len = raf.len.min(FAST_THUMB_HEADER_BYTES);
            if let Some(probe) = read_range(&mut file, raf.offset as u64, probe_len)
                && let Some(exif_thumb) = extract_exif_thumb_from_jpeg_bytes(&probe)
            {
                return Some(exif_thumb);
            }
        }
        if let Some(full) = read_range(&mut file, raf.offset as u64, raf.len)
            && is_valid_jpeg_start(&full)
        {
            return Some(ExtractedThumb {
                bytes: full,
                orientation: 1,
            });
        }
    }

    // 2. TIFF/IFD-based RAWs (ARW, CR2, NEF, ORF, RW2, DNG, PEF, SRW)
    if head.len() >= 8
        && (head[0..2] == *b"II" || head[0..2] == *b"MM")
        && let Some(thumb) = extract_from_tiff_sized(&mut file, file_len, Some(prefer_min_bytes))
    {
        return Some(thumb);
    }

    // 3. Canon CR3 / other container: fast scan only the first 512 KB for THMB/PRVW JPEG
    let quick_len = file_len.min(FAST_RAW_THUMB_SCAN_BYTES);
    if let Some(quick_data) = read_range(&mut file, 0, quick_len)
        && let Some(slice) = scan_jpegs_in_slice(&quick_data, Some(prefer_min_bytes))
    {
        return Some(ExtractedThumb {
            bytes: slice.to_vec(),
            orientation: 1,
        });
    }

    // Fallback to full embedded JPEG extraction using the already-open file handle
    extract_embedded_jpeg_from_file(&mut file, file_len, head)
}

/// Fast Pure-Rust extraction of the largest embedded JPEG preview + primary IFD0 orientation
/// from RAW camera files in a single file open (for Loupe view).
pub fn extract_embedded_jpeg_with_orientation(path: &Path) -> Option<ExtractedThumb> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len() as usize;
    if file_len < 64 {
        return None;
    }

    let head = read_up_to(&mut file, 128)?;
    let head = head.as_slice();

    extract_embedded_jpeg_from_file(&mut file, file_len, head)
}

pub fn extract_embedded_jpeg(path: &Path) -> Option<Vec<u8>> {
    extract_embedded_jpeg_with_orientation(path).map(|t| t.bytes)
}

fn extract_embedded_jpeg_from_file(
    file: &mut File,
    file_len: usize,
    head: &[u8],
) -> Option<ExtractedThumb> {
    // 1. Fujifilm RAF fast path (exact offset at 0x54, length at 0x58)
    if let Some(raf) = parse_raf_jpeg_span(head, file_len)
        && let Some(buf) = read_range(file, raf.offset as u64, raf.len)
        && is_valid_jpeg_start(&buf)
    {
        return Some(ExtractedThumb {
            bytes: buf,
            orientation: 1,
        });
    }

    // 2. TIFF/IFD-based RAW fast path (ARW, CR2, NEF, DNG, ORF, RW2, PEF, SRW, ...)
    if head.len() >= 8
        && (head[0..2] == *b"II" || head[0..2] == *b"MM")
        && let Some(thumb) = extract_from_tiff_sized(file, file_len, None)
    {
        if thumb.bytes.len() >= MIN_GOOD_PREVIEW_BYTES {
            return Some(thumb);
        }
        if let Some(scanned) = scan_largest_jpeg(file, file_len)
            && scanned.len() > thumb.bytes.len()
        {
            return Some(ExtractedThumb {
                bytes: scanned,
                orientation: thumb.orientation,
            });
        }
        return Some(thumb);
    }

    // 3. Canon CR3 (ISOBMFF) or unknown RAW container -> scan embedded JPEG segments
    scan_largest_jpeg(file, file_len).map(|bytes| ExtractedThumb {
        bytes,
        orientation: 1,
    })
}

/// If `prefer_min_bytes` is `Some(min)`, selects the smallest valid JPEG >= `min` (fast thumbnail).
/// If `None`, selects the largest valid JPEG (full-res Loupe preview).
/// Also extracts the primary IFD0 orientation tag (`0x0112`) from the already-read TIFF buffer.
fn extract_from_tiff_sized(
    file: &mut File,
    file_len: usize,
    prefer_min_bytes: Option<usize>,
) -> Option<ExtractedThumb> {
    let meta_len = file_len.min(if prefer_min_bytes.is_some() {
        512 * 1024
    } else {
        2 * 1024 * 1024
    });
    let data = read_range(file, 0, meta_len)?;
    if data.len() < 8 {
        return None;
    }

    let le = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };

    let magic = read_u16(&data, 2, le)?;
    if !matches!(magic, 42 | 0x4F52 | 0x5352 | 0x0055) {
        return None;
    }

    let first_ifd = read_u32(&data, 4, le)? as usize;
    let mut queue = vec![first_ifd];
    let mut visited = Vec::new();
    let mut candidates: Vec<JpegSpan> = Vec::new();
    let mut primary_orientation: Option<u16> = None;

    while let Some(ifd_off) = queue.pop() {
        if ifd_off == 0
            || ifd_off.checked_add(2).is_none_or(|end| end > data.len())
            || visited.contains(&ifd_off)
            || visited.len() > 64
        {
            continue;
        }
        visited.push(ifd_off);

        let entry_count = read_u16(&data, ifd_off, le)? as usize;
        if entry_count > 512 {
            continue;
        }
        let entries_start = ifd_off + 2;
        let Some(entries_end) = entry_count
            .checked_mul(12)
            .and_then(|b| entries_start.checked_add(b))
        else {
            continue;
        };
        if entries_end > data.len() {
            continue;
        }

        let mut jpeg_off: Option<usize> = None;
        let mut jpeg_len: Option<usize> = None;
        let mut strip_off: Option<usize> = None;
        let mut strip_len: Option<usize> = None;

        for i in 0..entry_count {
            let e = entries_start + i * 12;
            let tag = read_u16(&data, e, le)?;
            let typ = read_u16(&data, e + 2, le)?;
            let count = read_u32(&data, e + 4, le)? as usize;
            let val_or_off = read_u32(&data, e + 8, le)? as usize;

            match tag {
                0x0112 if ifd_off == first_ifd || primary_orientation.is_none() => {
                    if let Some(val) = read_u16(&data, e + 8, le)
                        && (1..=8).contains(&val)
                    {
                        primary_orientation = Some(val);
                    }
                }
                0x0201 => jpeg_off = Some(val_or_off),
                0x0202 => jpeg_len = Some(val_or_off),
                0x0111 if count == 1 => strip_off = Some(val_or_off),
                0x0117 if count == 1 => strip_len = Some(val_or_off),
                0x002E
                    if count > 1024
                        && val_or_off
                            .checked_add(count)
                            .is_some_and(|end| end <= file_len) =>
                {
                    candidates.push(JpegSpan {
                        offset: val_or_off,
                        len: count,
                    });
                }
                0x014A => {
                    if count == 1 {
                        queue.push(val_or_off);
                    } else if matches!(typ, 4 | 13) && count <= 16 {
                        for k in 0..count {
                            if let Some(off) =
                                k.checked_mul(4).and_then(|d| val_or_off.checked_add(d))
                                && let Some(sub) = read_u32(&data, off, le)
                            {
                                queue.push(sub as usize);
                            }
                        }
                    }
                }
                0x8769 => {
                    queue.push(val_or_off);
                }
                _ => {}
            }
        }

        if let (Some(off), Some(len)) = (jpeg_off, jpeg_len)
            && len > 1024
            && off.saturating_add(len) <= file_len
        {
            candidates.push(JpegSpan { offset: off, len });
        }

        if let (Some(off), Some(len)) = (strip_off, strip_len)
            && len > 1024
            && off.saturating_add(len) <= file_len
        {
            candidates.push(JpegSpan { offset: off, len });
        }

        if entries_end + 4 <= data.len()
            && let Some(next_ifd) = read_u32(&data, entries_end, le)
            && next_ifd > 0
        {
            queue.push(next_ifd as usize);
        }
    }

    if let Some(min_bytes) = prefer_min_bytes {
        candidates.sort_by(|a, b| {
            let a_ok = a.len >= min_bytes;
            let b_ok = b.len >= min_bytes;
            match (a_ok, b_ok) {
                (true, true) => a.len.cmp(&b.len),
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                (false, false) => b.len.cmp(&a.len),
            }
        });
    } else {
        candidates.sort_by_key(|a| std::cmp::Reverse(a.len));
    }

    let orientation = primary_orientation.unwrap_or(1);

    for cand in candidates {
        if cand.len > 25 * 1024 * 1024
            || cand
                .offset
                .checked_add(cand.len)
                .is_none_or(|end| end > file_len)
        {
            continue;
        }
        if cand.offset.saturating_add(cand.len) <= data.len() {
            let slice = &data[cand.offset..cand.offset + cand.len];
            if is_valid_jpeg_start(slice) {
                return Some(ExtractedThumb {
                    bytes: slice.to_vec(),
                    orientation,
                });
            }
            continue;
        }

        let mut magic4 = [0u8; 4];
        if file.seek(SeekFrom::Start(cand.offset as u64)).is_ok()
            && file.read_exact(&mut magic4).is_ok()
            && is_valid_jpeg_start(&magic4)
            && let Some(bytes) = read_range(file, cand.offset as u64, cand.len)
        {
            return Some(ExtractedThumb { bytes, orientation });
        }
    }

    None
}

fn scan_largest_jpeg(file: &mut File, file_len: usize) -> Option<Vec<u8>> {
    let scan_len = file_len.min(MAX_SCAN_BYTES);
    let data = read_range(file, 0, scan_len)?;
    scan_jpegs_in_slice(&data, None).map(|s| s.to_vec())
}

/// Scans embedded `SOI..EOI` JPEG segments in `data`.
/// - `prefer_min_bytes = Some(min)`: picks the smallest valid JPEG `>= min` (falling back to the largest below `min`).
/// - `prefer_min_bytes = None`: picks the largest valid JPEG (`> 2048` bytes).
fn scan_jpegs_in_slice(data: &[u8], prefer_min_bytes: Option<usize>) -> Option<&[u8]> {
    let mut best_above: Option<&[u8]> = None;
    let mut best_below: Option<&[u8]> = None;
    let mut i = 0;

    while i + 4 < data.len() {
        if data[i] == 0xFF
            && data[i + 1] == 0xD8
            && data[i + 2] == 0xFF
            && is_valid_jpeg_start(&data[i..])
            && let Some(end) = find_jpeg_end(data, i)
        {
            let slice = &data[i..end];
            match prefer_min_bytes {
                Some(min_bytes) if slice.len() >= min_bytes => {
                    if best_above.is_none_or(|b| slice.len() < b.len()) {
                        best_above = Some(slice);
                    }
                }
                _ => {
                    if slice.len() > 2048 && best_below.is_none_or(|b| slice.len() > b.len()) {
                        best_below = Some(slice);
                    }
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }

    best_above.or(best_below)
}

fn find_jpeg_end(data: &[u8], start: usize) -> Option<usize> {
    let mut pos = start + 2;
    let len = data.len();

    while pos + 2 <= len {
        if data[pos] != 0xFF {
            return None;
        }
        while pos < len && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= len {
            return None;
        }

        let marker = data[pos];
        pos += 1;

        match marker {
            0xD9 => return Some(pos),
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            0xDA => {
                if pos + 2 > len {
                    return None;
                }
                let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if seg_len < 2 || pos + seg_len > len {
                    return None;
                }
                pos += seg_len;

                while pos + 1 < len {
                    if data[pos] == 0xFF {
                        let next = data[pos + 1];
                        if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                            pos += 2;
                            continue;
                        }
                        if next == 0xD9 {
                            return Some(pos + 2);
                        }
                        if next == 0xFF {
                            pos += 1;
                            continue;
                        }
                        break;
                    }
                    pos += 1;
                }
            }
            _ => {
                if pos + 2 > len {
                    return None;
                }
                let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if seg_len < 2 || pos + seg_len > len {
                    return None;
                }
                pos += seg_len;
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::jpeg_meta::make_fake_jpeg;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn extracts_raf_embedded_jpeg_by_header_offset() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_raf_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let raf_path = dir.join("DSCF0001.RAF");

        let jpeg = make_fake_jpeg(5000);
        let mut buf = vec![0u8; 0x100];
        buf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        buf[0x54..0x58].copy_from_slice(&(0x100u32).to_be_bytes());
        buf[0x58..0x5C].copy_from_slice(&(jpeg.len() as u32).to_be_bytes());
        buf.extend_from_slice(&jpeg);
        fs::write(&raf_path, &buf).unwrap();

        let extracted = extract_embedded_jpeg(&raf_path).expect("RAF jpeg extracted");
        assert_eq!(extracted, jpeg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scanner_picks_largest_embedded_jpeg() {
        let small = make_fake_jpeg(2500);
        let large = make_fake_jpeg(12000);
        let mut blob = vec![0x00; 128];
        blob.extend_from_slice(&small);
        blob.extend_from_slice(&[0xAA; 64]);
        blob.extend_from_slice(&large);
        blob.extend_from_slice(&[0xBB; 32]);

        let best = scan_jpegs_in_slice(&blob, None).expect("found largest jpeg");
        assert_eq!(best, large.as_slice());
    }

    #[test]
    fn extracts_tiff_raw_jpeg_and_orientation_in_single_open() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_tiff_orient_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let raw_path = dir.join("DSC0001.ARW");

        let preview = make_fake_jpeg(4000);
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());

        let jpeg_off = 50u32;
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&jpeg_off.to_le_bytes());
        tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(preview.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&preview);

        fs::write(&raw_path, &tiff).unwrap();

        let extracted = extract_embedded_jpeg_with_orientation(&raw_path)
            .expect("TIFF embedded preview extracted");
        assert_eq!(extracted.orientation, 8);
        assert_eq!(extracted.bytes, preview);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_out_of_bounds_panasonic_rw2_tag_without_panic() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_rw2_oob_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let rw2_path = dir.join("P1000001.RW2");

        // Panasonic RW2 magic 0x0055 with tag 0x002E pointing past EOF / u32::MAX overflow
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&0x0055u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x002Eu16.to_le_bytes());
        tiff.extend_from_slice(&7u16.to_le_bytes());
        tiff.extend_from_slice(&(10_000_000u32).to_le_bytes());
        tiff.extend_from_slice(&(u32::MAX - 100).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.resize(128, 0);

        fs::write(&rw2_path, &tiff).unwrap();
        assert!(extract_embedded_jpeg_with_orientation(&rw2_path).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
