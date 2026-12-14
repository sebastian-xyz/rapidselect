use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::preview::jpeg_meta::{
    ExtractedThumb, FAST_THUMB_HEADER_BYTES, JpegSpan, MAX_EMBEDDED_JPEG_BYTES,
    extract_exif_thumb_from_jpeg_bytes, is_valid_jpeg_start, parse_tiff_orientation,
    read_jpeg_span_checked, read_range, read_u16, read_u32, read_up_to,
};

const MIN_GOOD_PREVIEW_BYTES: usize = 48 * 1024;
const MAX_SCAN_BYTES: u64 = 128 * 1024 * 1024;
const SCAN_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const FAST_RAW_THUMB_SCAN_BYTES: usize = 512 * 1024;
const MAX_ISOBMFF_DEPTH: usize = 8;
const MAX_ISOBMFF_BOXES: usize = 256;
const MAX_CROSS_BOUNDARY_PROBES_PER_CHUNK: usize = 16;

fn parse_raf_jpeg_span(head: &[u8], file_len: u64) -> Option<JpegSpan> {
    if head.len() < 0x5C || !head.starts_with(b"FUJIFILMCCD-RAW ") {
        return None;
    }
    let offset = u32::from_be_bytes([head[0x54], head[0x55], head[0x56], head[0x57]]) as u64;
    let len = u32::from_be_bytes([head[0x58], head[0x59], head[0x5A], head[0x5B]]) as usize;
    if len > 1024
        && len <= MAX_EMBEDDED_JPEG_BYTES
        && offset
            .checked_add(len as u64)
            .is_some_and(|end| end <= file_len)
    {
        Some(JpegSpan { offset, len })
    } else {
        None
    }
}

fn is_cr3_ftyp_header(head: &[u8]) -> bool {
    if head.len() < 16 || &head[4..8] != b"ftyp" {
        return false;
    }
    if &head[8..12] == b"crx " {
        return true;
    }
    let box_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let limit = box_size.min(head.len());
    let mut off = 16usize;
    while off + 4 <= limit {
        if &head[off..off + 4] == b"crx " {
            return true;
        }
        off += 4;
    }
    false
}

/// Fast extraction of a compact thumbnail JPEG + primary IFD0 orientation from a RAW file
/// in a single file open (avoids decoding 24–60 MP full previews or opening the file twice).
/// `prefer_min_bytes`: e.g. 3_000 for filmstrip (instant ~160px–600px thumb), 25_000 for crisp grid tiles.
pub fn extract_raw_thumb_with_orientation(
    path: &Path,
    prefer_min_bytes: usize,
) -> Option<ExtractedThumb> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 64 {
        return None;
    }

    let head = read_up_to(&mut file, 128)?;
    let head = head.as_slice();

    // 1. Fuji RAF: extract EXIF thumbnail + orientation directly from the first 128 KB of its embedded JPEG.
    // Fail closed if a known RAF header declares an invalid/oversized/non-JPEG span instead of
    // scanning up to 128 MiB of corrupt data.
    if head.starts_with(b"FUJIFILMCCD-RAW ") {
        let raf = parse_raf_jpeg_span(head, file_len)?;
        if prefer_min_bytes <= 10_000 {
            let probe_len = raf.len.min(FAST_THUMB_HEADER_BYTES);
            if let Some(probe) =
                read_jpeg_span_checked(&mut file, raf.offset, probe_len, FAST_THUMB_HEADER_BYTES)
                && let Some(exif_thumb) = extract_exif_thumb_from_jpeg_bytes(&probe)
            {
                return Some(exif_thumb);
            }
        }
        let full = read_jpeg_span_checked(&mut file, raf.offset, raf.len, MAX_EMBEDDED_JPEG_BYTES)?;
        return Some(ExtractedThumb {
            bytes: full,
            orientation: 1,
        });
    }

    // 2. TIFF/IFD-based RAWs (ARW, CR2, NEF, ORF, RW2, DNG, PEF, SRW)
    if head.len() >= 8
        && (head[0..2] == *b"II" || head[0..2] == *b"MM")
        && let Some(thumb) = extract_from_tiff_sized(&mut file, file_len, Some(prefer_min_bytes))
    {
        return Some(thumb);
    }

    // 3. Canon CR3 (ISOBMFF): index-based box walk using bounded seeks
    if is_cr3_ftyp_header(head)
        && let Some(thumb) = extract_from_cr3_isobmff(&mut file, file_len, Some(prefer_min_bytes))
    {
        return Some(thumb);
    }

    // 4. Other container: fast scan only the first 512 KB for THMB/PRVW JPEG
    let quick_len = file_len.min(FAST_RAW_THUMB_SCAN_BYTES as u64) as usize;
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
    let file_len = file.metadata().ok()?.len();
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
    file_len: u64,
    head: &[u8],
) -> Option<ExtractedThumb> {
    // 1. Fujifilm RAF fast path (exact offset at 0x54, length at 0x58); fail closed on corrupt spans.
    if head.starts_with(b"FUJIFILMCCD-RAW ") {
        let raf = parse_raf_jpeg_span(head, file_len)?;
        let buf = read_jpeg_span_checked(file, raf.offset, raf.len, MAX_EMBEDDED_JPEG_BYTES)?;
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

    // 3. Canon CR3 (ISOBMFF) index-based preview extraction
    if is_cr3_ftyp_header(head)
        && let Some(thumb) = extract_from_cr3_isobmff(file, file_len, None)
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

    // 4. Unknown RAW container -> bounded chunked scan for embedded JPEG segments
    scan_largest_jpeg(file, file_len).map(|bytes| ExtractedThumb {
        bytes,
        orientation: 1,
    })
}

fn sort_candidates(candidates: &mut [JpegSpan], prefer_min_bytes: Option<usize>) {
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
}

struct IsoBox {
    box_type: [u8; 4],
    payload_start: u64,
    box_end: u64,
}

struct Cr3ScanState {
    candidates: Vec<JpegSpan>,
    primary_orientation: Option<u16>,
    boxes_visited: usize,
}

fn read_isobmff_box(file: &mut File, pos: u64, limit: u64) -> Option<IsoBox> {
    if pos.checked_add(8).is_none_or(|end| end > limit) {
        return None;
    }
    file.seek(SeekFrom::Start(pos)).ok()?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (payload_start, box_end) = if size32 == 1 {
        if pos.checked_add(16).is_none_or(|end| end > limit) {
            return None;
        }
        let mut ext = [0u8; 8];
        file.read_exact(&mut ext).ok()?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 {
            return None;
        }
        (pos + 16, pos.checked_add(size64)?)
    } else if size32 == 0 {
        (pos + 8, limit)
    } else if size32 >= 8 {
        (pos + 8, pos.checked_add(size32)?)
    } else {
        return None;
    };
    if box_end > limit || box_end <= pos || payload_start > box_end {
        return None;
    }
    Some(IsoBox {
        box_type,
        payload_start,
        box_end,
    })
}

fn looks_like_box_header(bytes: &[u8], container_remaining: u64) -> bool {
    if bytes.len() < 8 {
        return false;
    }
    let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
    let valid_size = size == 1 || (size >= 8 && size <= container_remaining);
    let valid_fourcc = bytes[4..8]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b' ' || *b == b'_');
    valid_size && valid_fourcc
}

fn probe_cr3_jpeg_box(file: &mut File, payload_start: u64, box_end: u64) -> Option<JpegSpan> {
    let payload_len = box_end.checked_sub(payload_start)?;
    if payload_len <= 1024 {
        return None;
    }
    let probe_len = payload_len.min(64) as usize;
    let probe = read_range(file, payload_start, probe_len)?;

    if probe.len() >= 20 {
        // Canon CR3 PRVW layout: big-endian JPEG byte length at +12..+16, JPEG SOI at +16
        let prvw_len = u32::from_be_bytes([probe[12], probe[13], probe[14], probe[15]]) as usize;
        if prvw_len > 1024
            && prvw_len <= MAX_EMBEDDED_JPEG_BYTES
            && 16u64
                .checked_add(prvw_len as u64)
                .is_some_and(|end| end <= payload_len)
            && is_valid_jpeg_start(&probe[16..20])
        {
            return Some(JpegSpan {
                offset: payload_start + 16,
                len: prvw_len,
            });
        }
        // Canon CR3 THMB layout: big-endian JPEG byte length at +8..+12, JPEG SOI at +16
        let thmb_len = u32::from_be_bytes([probe[8], probe[9], probe[10], probe[11]]) as usize;
        if thmb_len > 1024
            && thmb_len <= MAX_EMBEDDED_JPEG_BYTES
            && 16u64
                .checked_add(thmb_len as u64)
                .is_some_and(|end| end <= payload_len)
            && is_valid_jpeg_start(&probe[16..20])
        {
            return Some(JpegSpan {
                offset: payload_start + 16,
                len: thmb_len,
            });
        }
    }

    for off in 0..probe.len().saturating_sub(3) {
        if is_valid_jpeg_start(&probe[off..]) {
            let rem = payload_len.saturating_sub(off as u64);
            if rem > 1024 && rem <= MAX_EMBEDDED_JPEG_BYTES as u64 {
                return Some(JpegSpan {
                    offset: payload_start + off as u64,
                    len: rem as usize,
                });
            }
        }
    }

    None
}

fn parse_stbl_candidates(
    file: &mut File,
    start: u64,
    end: u64,
    file_len: u64,
    state: &mut Cr3ScanState,
) {
    let mut offsets: Vec<u64> = Vec::new();
    let mut sizes: Vec<usize> = Vec::new();
    let mut constant_size: Option<usize> = None;

    let mut pos = start;
    while pos < end && state.boxes_visited < MAX_ISOBMFF_BOXES {
        let Some(b) = read_isobmff_box(file, pos, end) else {
            break;
        };
        state.boxes_visited += 1;
        let payload_len = b.box_end - b.payload_start;
        match &b.box_type {
            b"stco" if payload_len >= 12 => {
                let read_len = payload_len.min(8 + 4 * 4) as usize;
                if let Some(buf) = read_range(file, b.payload_start, read_len) {
                    let count = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                    for i in 0..count.min(4) {
                        let off = 8 + i * 4;
                        if off + 4 <= buf.len() {
                            offsets.push(u32::from_be_bytes([
                                buf[off],
                                buf[off + 1],
                                buf[off + 2],
                                buf[off + 3],
                            ]) as u64);
                        }
                    }
                }
            }
            b"co64" if payload_len >= 16 => {
                let read_len = payload_len.min(8 + 4 * 8) as usize;
                if let Some(buf) = read_range(file, b.payload_start, read_len) {
                    let count = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                    for i in 0..count.min(4) {
                        let off = 8 + i * 8;
                        if off + 8 <= buf.len() {
                            offsets.push(u64::from_be_bytes([
                                buf[off],
                                buf[off + 1],
                                buf[off + 2],
                                buf[off + 3],
                                buf[off + 4],
                                buf[off + 5],
                                buf[off + 6],
                                buf[off + 7],
                            ]));
                        }
                    }
                }
            }
            b"stsz" if payload_len >= 12 => {
                let read_len = payload_len.min(12 + 4 * 4) as usize;
                if let Some(buf) = read_range(file, b.payload_start, read_len) {
                    let sample_size = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                    if sample_size > 0 {
                        constant_size = Some(sample_size);
                    } else {
                        let count = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
                        for i in 0..count.min(4) {
                            let off = 12 + i * 4;
                            if off + 4 <= buf.len() {
                                sizes.push(u32::from_be_bytes([
                                    buf[off],
                                    buf[off + 1],
                                    buf[off + 2],
                                    buf[off + 3],
                                ]) as usize);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        pos = b.box_end;
    }

    for (idx, &offset) in offsets.iter().enumerate() {
        let Some(len) = constant_size.or_else(|| sizes.get(idx).copied()) else {
            continue;
        };
        if len > 1024
            && len <= MAX_EMBEDDED_JPEG_BYTES
            && offset
                .checked_add(len as u64)
                .is_some_and(|e| e <= file_len)
        {
            state.candidates.push(JpegSpan { offset, len });
        }
    }
}

fn walk_isobmff_boxes(
    file: &mut File,
    start: u64,
    end: u64,
    file_len: u64,
    depth: usize,
    state: &mut Cr3ScanState,
) {
    if depth > MAX_ISOBMFF_DEPTH {
        return;
    }
    let mut pos = start;
    while pos < end && state.boxes_visited < MAX_ISOBMFF_BOXES {
        let Some(b) = read_isobmff_box(file, pos, end) else {
            break;
        };
        state.boxes_visited += 1;
        match &b.box_type {
            b"moov" | b"trak" | b"mdia" | b"minf" => {
                walk_isobmff_boxes(file, b.payload_start, b.box_end, file_len, depth + 1, state);
            }
            b"stbl" => {
                parse_stbl_candidates(file, b.payload_start, b.box_end, file_len, state);
            }
            b"uuid" => {
                let payload_len = b.box_end - b.payload_start;
                if payload_len >= 24 {
                    let probe_len = payload_len.min(32) as usize;
                    if let Some(probe) = read_range(file, b.payload_start, probe_len) {
                        if probe.len() >= 24
                            && looks_like_box_header(&probe[16..24], payload_len - 16)
                        {
                            walk_isobmff_boxes(
                                file,
                                b.payload_start + 16,
                                b.box_end,
                                file_len,
                                depth + 1,
                                state,
                            );
                        } else if probe.len() >= 32
                            && looks_like_box_header(&probe[24..32], payload_len - 24)
                        {
                            walk_isobmff_boxes(
                                file,
                                b.payload_start + 24,
                                b.box_end,
                                file_len,
                                depth + 1,
                                state,
                            );
                        }
                    }
                }
            }
            b"CMT1" => {
                if state.primary_orientation.is_none() {
                    let read_len = (b.box_end - b.payload_start).min(64 * 1024) as usize;
                    if read_len >= 12
                        && let Some(tiff) = read_range(file, b.payload_start, read_len)
                    {
                        state.primary_orientation = parse_tiff_orientation(&tiff);
                    }
                }
            }
            b"PRVW" | b"THMB" => {
                if let Some(span) = probe_cr3_jpeg_box(file, b.payload_start, b.box_end) {
                    state.candidates.push(span);
                }
            }
            _ => {}
        }
        pos = b.box_end;
    }
}

/// Index-based Canon CR3 / ISOBMFF extractor that walks container box headers using
/// bounded seeks (skipping `mdat` payloads) so `PRVW`, `THMB`, and JPEG track samples
/// are found reliably even when stored past 32 MiB.
fn extract_from_cr3_isobmff(
    file: &mut File,
    file_len: u64,
    prefer_min_bytes: Option<usize>,
) -> Option<ExtractedThumb> {
    let mut state = Cr3ScanState {
        candidates: Vec::new(),
        primary_orientation: None,
        boxes_visited: 0,
    };

    walk_isobmff_boxes(file, 0, file_len, file_len, 0, &mut state);
    if state.candidates.is_empty() {
        return None;
    }

    sort_candidates(&mut state.candidates, prefer_min_bytes);
    let orientation = state.primary_orientation.unwrap_or(1);

    for cand in state.candidates {
        if let Some(bytes) =
            read_jpeg_span_checked(file, cand.offset, cand.len, MAX_EMBEDDED_JPEG_BYTES)
        {
            return Some(ExtractedThumb { bytes, orientation });
        }
    }

    None
}

/// If `prefer_min_bytes` is `Some(min)`, selects the smallest valid JPEG >= `min` (fast thumbnail).
/// If `None`, selects the largest valid JPEG (full-res Loupe preview).
/// Also extracts the primary IFD0 orientation tag (`0x0112`) from the already-read TIFF buffer.
fn extract_from_tiff_sized(
    file: &mut File,
    file_len: u64,
    prefer_min_bytes: Option<usize>,
) -> Option<ExtractedThumb> {
    let meta_cap: u64 = if prefer_min_bytes.is_some() {
        512 * 1024
    } else {
        2 * 1024 * 1024
    };
    let meta_len = file_len.min(meta_cap) as usize;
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

        let mut jpeg_off: Option<u64> = None;
        let mut jpeg_len: Option<usize> = None;
        let mut strip_off: Option<u64> = None;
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
                0x0201 => jpeg_off = Some(val_or_off as u64),
                0x0202 => jpeg_len = Some(val_or_off),
                0x0111 if count == 1 => strip_off = Some(val_or_off as u64),
                0x0117 if count == 1 => strip_len = Some(val_or_off),
                0x002E
                    if count > 1024
                        && count <= MAX_EMBEDDED_JPEG_BYTES
                        && (val_or_off as u64)
                            .checked_add(count as u64)
                            .is_some_and(|end| end <= file_len) =>
                {
                    candidates.push(JpegSpan {
                        offset: val_or_off as u64,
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
            && len <= MAX_EMBEDDED_JPEG_BYTES
            && off
                .checked_add(len as u64)
                .is_some_and(|end| end <= file_len)
        {
            candidates.push(JpegSpan { offset: off, len });
        }

        if let (Some(off), Some(len)) = (strip_off, strip_len)
            && len > 1024
            && len <= MAX_EMBEDDED_JPEG_BYTES
            && off
                .checked_add(len as u64)
                .is_some_and(|end| end <= file_len)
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

    sort_candidates(&mut candidates, prefer_min_bytes);
    let orientation = primary_orientation.unwrap_or(1);

    for cand in candidates {
        if cand.len > MAX_EMBEDDED_JPEG_BYTES
            || cand
                .offset
                .checked_add(cand.len as u64)
                .is_none_or(|end| end > file_len)
        {
            continue;
        }
        if cand
            .offset
            .checked_add(cand.len as u64)
            .is_some_and(|end| end <= data.len() as u64)
        {
            let start = cand.offset as usize;
            let slice = &data[start..start + cand.len];
            if is_valid_jpeg_start(slice) {
                return Some(ExtractedThumb {
                    bytes: slice.to_vec(),
                    orientation,
                });
            }
            continue;
        }

        if let Some(bytes) =
            read_jpeg_span_checked(file, cand.offset, cand.len, MAX_EMBEDDED_JPEG_BYTES)
        {
            return Some(ExtractedThumb { bytes, orientation });
        }
    }

    None
}

fn read_chunk_at(file: &mut File, offset: u64, dst: &mut [u8]) -> Option<usize> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut filled = 0;
    while filled < dst.len() {
        match file.read(&mut dst[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(filled)
}

/// Scans `file` in bounded 4 MiB chunks up to 128 MiB, handling embedded JPEG `SOI..EOI`
/// spans cleanly across chunk boundaries up to `MAX_EMBEDDED_JPEG_BYTES`.
fn scan_largest_jpeg(file: &mut File, file_len: u64) -> Option<Vec<u8>> {
    let scan_limit = file_len.min(MAX_SCAN_BYTES);
    if scan_limit < 2048 {
        return None;
    }

    let chunk_cap = (scan_limit as usize).min(SCAN_CHUNK_BYTES);
    let mut buf = vec![0u8; chunk_cap];
    let mut best_span: Option<JpegSpan> = None;
    let mut chunk_start: u64 = 0;

    while chunk_start < scan_limit {
        let to_read = (scan_limit - chunk_start).min(chunk_cap as u64) as usize;
        let n = read_chunk_at(file, chunk_start, &mut buf[..to_read])?;
        if n < 4 {
            break;
        }
        let chunk = &buf[..n];
        let is_last_chunk = chunk_start + n as u64 >= scan_limit;
        let mut i = 0usize;
        let mut cross_probes = 0usize;
        let mut jump_to: Option<u64> = None;

        while i + 4 <= chunk.len() {
            if chunk[i] == 0xFF
                && chunk[i + 1] == 0xD8
                && chunk[i + 2] == 0xFF
                && is_valid_jpeg_start(&chunk[i..])
            {
                match find_jpeg_end_status(chunk, i) {
                    JpegEndResult::Found(end) => {
                        let jpeg_len = end - i;
                        if jpeg_len > 2048
                            && jpeg_len <= MAX_EMBEDDED_JPEG_BYTES
                            && best_span.is_none_or(|b| jpeg_len > b.len)
                        {
                            best_span = Some(JpegSpan {
                                offset: chunk_start + i as u64,
                                len: jpeg_len,
                            });
                        }
                        i = end;
                        continue;
                    }
                    JpegEndResult::Truncated
                        if !is_last_chunk && cross_probes < MAX_CROSS_BOUNDARY_PROBES_PER_CHUNK =>
                    {
                        cross_probes += 1;
                        let abs_start = chunk_start + i as u64;
                        if let Some(jpeg_len) = find_jpeg_end_in_file(
                            file,
                            abs_start,
                            scan_limit,
                            MAX_EMBEDDED_JPEG_BYTES,
                        ) {
                            if jpeg_len > 2048
                                && jpeg_len <= MAX_EMBEDDED_JPEG_BYTES
                                && best_span.is_none_or(|b| jpeg_len > b.len)
                            {
                                best_span = Some(JpegSpan {
                                    offset: abs_start,
                                    len: jpeg_len,
                                });
                            }
                            let abs_end = abs_start + jpeg_len as u64;
                            if abs_end >= chunk_start + n as u64 {
                                jump_to = Some(abs_end);
                                break;
                            }
                            i = (abs_end - chunk_start) as usize;
                            continue;
                        }
                    }
                    JpegEndResult::Invalid | JpegEndResult::Truncated => {}
                }
            }
            i += 1;
        }

        if let Some(next) = jump_to {
            chunk_start = next;
        } else if is_last_chunk {
            break;
        } else {
            chunk_start += n.saturating_sub(3).max(1) as u64;
        }
    }

    let best = best_span?;
    read_jpeg_span_checked(file, best.offset, best.len, MAX_EMBEDDED_JPEG_BYTES)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JpegEndResult {
    Found(usize),
    Invalid,
    Truncated,
}

struct BoundedChunkReader<'a> {
    file: &'a mut File,
    abs_pos: u64,
    limit: u64,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl<'a> BoundedChunkReader<'a> {
    fn new(file: &'a mut File, start: u64, limit: u64) -> Option<Self> {
        if start > limit {
            return None;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        Some(Self {
            file,
            abs_pos: start,
            limit,
            buf: vec![0u8; 64 * 1024],
            pos: 0,
            len: 0,
        })
    }

    fn current_offset(&self) -> u64 {
        self.abs_pos + self.pos as u64
    }

    fn refill(&mut self) -> Option<bool> {
        self.abs_pos += self.len as u64;
        self.pos = 0;
        self.len = 0;
        if self.abs_pos >= self.limit {
            return Some(false);
        }
        let remaining = (self.limit - self.abs_pos).min(self.buf.len() as u64) as usize;
        loop {
            match self.file.read(&mut self.buf[..remaining]) {
                Ok(0) => return Some(false),
                Ok(n) => {
                    self.len = n;
                    return Some(true);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    fn read_byte(&mut self) -> Option<u8> {
        if self.pos >= self.len && !self.refill()? {
            return None;
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Some(b)
    }

    fn read_u16_be(&mut self) -> Option<u16> {
        let hi = self.read_byte()?;
        let lo = self.read_byte()?;
        Some(u16::from_be_bytes([hi, lo]))
    }

    fn skip(&mut self, n: u64) -> Option<()> {
        let avail = (self.len - self.pos) as u64;
        if n <= avail {
            self.pos += n as usize;
            return Some(());
        }
        let target = self.current_offset().checked_add(n)?;
        if target > self.limit {
            return None;
        }
        self.file.seek(SeekFrom::Start(target)).ok()?;
        self.abs_pos = target;
        self.pos = 0;
        self.len = 0;
        Some(())
    }

    fn advance_to_ff(&mut self) -> Option<bool> {
        loop {
            if self.pos < self.len {
                if let Some(rel) = self.buf[self.pos..self.len].iter().position(|&b| b == 0xFF) {
                    self.pos += rel + 1;
                    return Some(true);
                }
                self.pos = self.len;
            }
            if !self.refill()? {
                return Some(false);
            }
        }
    }
}

fn find_jpeg_end_in_file(
    file: &mut File,
    start: u64,
    file_limit: u64,
    max_bytes: usize,
) -> Option<usize> {
    let limit = file_limit.min(start.saturating_add(max_bytes as u64));
    let mut r = BoundedChunkReader::new(file, start.checked_add(2)?, limit)?;
    let mut pending_marker: Option<u8> = None;

    loop {
        let marker = if let Some(m) = pending_marker.take() {
            m
        } else {
            if r.read_byte()? != 0xFF {
                return None;
            }
            let mut m = r.read_byte()?;
            while m == 0xFF {
                m = r.read_byte()?;
            }
            m
        };

        match marker {
            0xD9 => return usize::try_from(r.current_offset() - start).ok(),
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            0xDA => {
                let seg_len = r.read_u16_be()? as u64;
                if seg_len < 2 {
                    return None;
                }
                r.skip(seg_len - 2)?;

                loop {
                    if !r.advance_to_ff()? {
                        return None;
                    }
                    let mut next = r.read_byte()?;
                    while next == 0xFF {
                        next = r.read_byte()?;
                    }
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        continue;
                    }
                    if next == 0xD9 {
                        return usize::try_from(r.current_offset() - start).ok();
                    }
                    pending_marker = Some(next);
                    break;
                }
            }
            _ => {
                let seg_len = r.read_u16_be()? as u64;
                if seg_len < 2 {
                    return None;
                }
                r.skip(seg_len - 2)?;
            }
        }
    }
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
    match find_jpeg_end_status(data, start) {
        JpegEndResult::Found(end) => Some(end),
        JpegEndResult::Invalid | JpegEndResult::Truncated => None,
    }
}

fn find_jpeg_end_status(data: &[u8], start: usize) -> JpegEndResult {
    let mut pos = start + 2;
    let len = data.len();

    while pos + 2 <= len {
        if data[pos] != 0xFF {
            return JpegEndResult::Invalid;
        }
        while pos < len && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= len {
            return JpegEndResult::Truncated;
        }

        let marker = data[pos];
        pos += 1;

        match marker {
            0xD9 => return JpegEndResult::Found(pos),
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            0xDA => {
                if pos + 2 > len {
                    return JpegEndResult::Truncated;
                }
                let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if seg_len < 2 {
                    return JpegEndResult::Invalid;
                }
                if pos + seg_len > len {
                    return JpegEndResult::Truncated;
                }
                pos += seg_len;

                let mut saw_marker = false;
                while pos + 1 < len {
                    if data[pos] == 0xFF {
                        let next = data[pos + 1];
                        if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                            pos += 2;
                            continue;
                        }
                        if next == 0xD9 {
                            return JpegEndResult::Found(pos + 2);
                        }
                        if next == 0xFF {
                            pos += 1;
                            continue;
                        }
                        saw_marker = true;
                        break;
                    }
                    pos += 1;
                }
                if !saw_marker {
                    return JpegEndResult::Truncated;
                }
            }
            _ => {
                if pos + 2 > len {
                    return JpegEndResult::Truncated;
                }
                let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if seg_len < 2 {
                    return JpegEndResult::Invalid;
                }
                if pos + seg_len > len {
                    return JpegEndResult::Truncated;
                }
                pos += seg_len;
            }
        }
    }

    JpegEndResult::Truncated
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

    #[test]
    fn rejects_sparse_raf_with_huge_length_or_non_jpeg_magic() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "rapidselect_raf_bounds_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        // 1. Sparse RAF declaring a 2 GiB embedded JPEG length
        let huge_raf = dir.join("HUGE.RAF");
        {
            let mut hdr = vec![0u8; 0x100];
            hdr[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
            hdr[0x54..0x58].copy_from_slice(&(0x100u32).to_be_bytes());
            hdr[0x58..0x5C].copy_from_slice(&(2u32 * 1024 * 1024 * 1024).to_be_bytes());
            let mut f = File::create(&huge_raf).unwrap();
            f.write_all(&hdr).unwrap();
            f.set_len(2_500_000_000).unwrap();
        }
        assert!(extract_embedded_jpeg_with_orientation(&huge_raf).is_none());
        assert!(extract_raw_thumb_with_orientation(&huge_raf, 3_000).is_none());

        // 2. Sparse RAF with valid 20 MiB length but non-JPEG magic bytes (rejected before allocating 20 MiB)
        let bad_magic_raf = dir.join("BADMAGIC.RAF");
        {
            let mut hdr = vec![0u8; 0x104];
            hdr[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
            hdr[0x54..0x58].copy_from_slice(&(0x100u32).to_be_bytes());
            hdr[0x58..0x5C].copy_from_slice(&(20u32 * 1024 * 1024).to_be_bytes());
            hdr[0x100..0x104].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            let mut f = File::create(&bad_magic_raf).unwrap();
            f.write_all(&hdr).unwrap();
            f.set_len(25 * 1024 * 1024).unwrap();
        }
        assert!(extract_embedded_jpeg_with_orientation(&bad_magic_raf).is_none());
        assert!(extract_raw_thumb_with_orientation(&bad_magic_raf, 25_000).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scans_embedded_jpeg_past_32_mib_across_chunk_boundary() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "rapidselect_scan_past_32m_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let raw_path = dir.join("LARGE.RAW");

        let jpeg = make_fake_jpeg(60_000);
        // Place past 32 MiB and straddling the 36 MiB (9 * 4 MiB) chunk boundary
        let offset = 36u64 * 1024 * 1024 - 1024;
        {
            let mut f = File::create(&raw_path).unwrap();
            f.write_all(b"SYNTHRAW_CONTAINER_HEADER").unwrap();
            f.seek(SeekFrom::Start(offset)).unwrap();
            f.write_all(&jpeg).unwrap();
        }

        let extracted =
            extract_embedded_jpeg(&raw_path).expect("embedded JPEG past 32 MiB extracted");
        assert_eq!(extracted, jpeg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_cr3_isobmff_prvw_box_past_32_mib() {
        use std::io::Write;

        fn make_iso_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let size = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(size as usize);
            out.extend_from_slice(&size.to_be_bytes());
            out.extend_from_slice(box_type);
            out.extend_from_slice(payload);
            out
        }

        let dir = std::env::temp_dir().join(format!(
            "rapidselect_cr3_prvw_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let cr3_path = dir.join("IMG_0001.CR3");

        // Minimal TIFF for CMT1 with IFD0 orientation = 6
        let mut cmt1_tiff = Vec::new();
        cmt1_tiff.extend_from_slice(b"II");
        cmt1_tiff.extend_from_slice(&42u16.to_le_bytes());
        cmt1_tiff.extend_from_slice(&8u32.to_le_bytes());
        cmt1_tiff.extend_from_slice(&1u16.to_le_bytes());
        cmt1_tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        cmt1_tiff.extend_from_slice(&3u16.to_le_bytes());
        cmt1_tiff.extend_from_slice(&1u32.to_le_bytes());
        cmt1_tiff.extend_from_slice(&6u16.to_le_bytes());
        cmt1_tiff.extend_from_slice(&0u16.to_le_bytes());
        cmt1_tiff.extend_from_slice(&0u32.to_le_bytes());
        let cmt1_box = make_iso_box(b"CMT1", &cmt1_tiff);

        let thmb_jpeg = make_fake_jpeg(4_000);
        let mut thmb_payload = Vec::with_capacity(16 + thmb_jpeg.len());
        thmb_payload.extend_from_slice(&0u32.to_be_bytes());
        thmb_payload.extend_from_slice(&160u16.to_be_bytes());
        thmb_payload.extend_from_slice(&120u16.to_be_bytes());
        thmb_payload.extend_from_slice(&(thmb_jpeg.len() as u32).to_be_bytes());
        thmb_payload.extend_from_slice(&0u32.to_be_bytes());
        thmb_payload.extend_from_slice(&thmb_jpeg);
        let thmb_box = make_iso_box(b"THMB", &thmb_payload);

        let mut moov_uuid_payload = Vec::new();
        moov_uuid_payload.extend_from_slice(&[
            0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B,
            0x6A, 0x48,
        ]);
        moov_uuid_payload.extend_from_slice(&cmt1_box);
        moov_uuid_payload.extend_from_slice(&thmb_box);
        let moov_uuid = make_iso_box(b"uuid", &moov_uuid_payload);
        let moov_box = make_iso_box(b"moov", &moov_uuid);

        let ftyp_box = make_iso_box(b"ftyp", b"crx \x00\x00\x00\x01crx isom");

        let prvw_jpeg = make_fake_jpeg(60_000);
        let mut prvw_payload = Vec::with_capacity(16 + prvw_jpeg.len());
        prvw_payload.extend_from_slice(&0u32.to_be_bytes());
        prvw_payload.extend_from_slice(&1u16.to_be_bytes());
        prvw_payload.extend_from_slice(&1620u16.to_be_bytes());
        prvw_payload.extend_from_slice(&1080u16.to_be_bytes());
        prvw_payload.extend_from_slice(&1u16.to_be_bytes());
        prvw_payload.extend_from_slice(&(prvw_jpeg.len() as u32).to_be_bytes());
        prvw_payload.extend_from_slice(&prvw_jpeg);
        let prvw_box = make_iso_box(b"PRVW", &prvw_payload);

        let mut prvw_uuid_payload = Vec::new();
        prvw_uuid_payload.extend_from_slice(&[
            0xEA, 0xF4, 0x2B, 0x5E, 0x1C, 0x98, 0x4B, 0x88, 0xB9, 0xFB, 0xB7, 0xDC, 0x40, 0x6E,
            0x4D, 0x16,
        ]);
        prvw_uuid_payload.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        prvw_uuid_payload.extend_from_slice(&prvw_box);
        let prvw_uuid = make_iso_box(b"uuid", &prvw_uuid_payload);

        let mdat_payload_len: u64 = 34 * 1024 * 1024;
        let mdat_total_size = (8 + mdat_payload_len) as u32;
        {
            let mut f = File::create(&cr3_path).unwrap();
            f.write_all(&ftyp_box).unwrap();
            f.write_all(&moov_box).unwrap();
            f.write_all(&mdat_total_size.to_be_bytes()).unwrap();
            f.write_all(b"mdat").unwrap();
            f.seek(SeekFrom::Current(mdat_payload_len as i64)).unwrap();
            f.write_all(&prvw_uuid).unwrap();
        }

        let full = extract_embedded_jpeg_with_orientation(&cr3_path)
            .expect("CR3 PRVW past 32 MiB extracted");
        assert_eq!(full.orientation, 6);
        assert_eq!(full.bytes, prvw_jpeg);

        let thumb =
            extract_raw_thumb_with_orientation(&cr3_path, 3_000).expect("CR3 THMB extracted");
        assert_eq!(thumb.orientation, 6);
        assert_eq!(thumb.bytes, thmb_jpeg);

        let _ = fs::remove_dir_all(&dir);
    }
}
