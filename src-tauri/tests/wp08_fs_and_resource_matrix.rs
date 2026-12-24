//! WP-08 (`RS-086`): Filesystem, Resource & Concurrency Integration Matrix.
//!
//! End-to-end integration tests exercising `rapidselect_lib`'s public APIs across:
//! 1. Symlink & TOCTOU safety matrix (batch ops + `.rrdata` / `.xmp` sidecars)
//! 2. Parallel writers (concurrent `.rrdata`/`.xmp` sidecar writers & concurrent batch moves)
//! 3. Oversized files, decompression bombs, corrupt RAW headers, and `PreviewCache` budget stability

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rapidselect_lib::integration::batch_ops::{BatchAction, execute_batch_action};
use rapidselect_lib::preview::cache::{
    CachedImage, MAX_STANDARD_IMAGE_BYTES, PreviewCache, ProtocolKind, decode_image_bounded,
    read_bounded_file,
};
use rapidselect_lib::preview::raw_extract::{
    extract_embedded_jpeg_with_orientation, extract_raw_thumb_with_orientation,
};
use rapidselect_lib::sidecar::{
    ImageFlag, get_sidecar_path, get_xmp_path, read_sidecar, read_xmp_summary, set_color_label,
    set_series_tag, sync_summary_to_xmp, update_sidecar,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rapidselect_wp08_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn make_synthetic_png_header(width: u32, height: u32, color_type: u8) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

    let mut ihdr = Vec::with_capacity(17);
    ihdr.extend_from_slice(b"IHDR");
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(&ihdr);
    out.extend_from_slice(&png_crc32(&ihdr).to_be_bytes());

    let idat = b"IDAT\x78\x9c\x03\x00\x00\x00\x00\x01";
    out.extend_from_slice(&((idat.len() - 4) as u32).to_be_bytes());
    out.extend_from_slice(idat);
    out.extend_from_slice(&png_crc32(idat).to_be_bytes());

    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(b"IEND");
    out.extend_from_slice(&png_crc32(b"IEND").to_be_bytes());
    out
}

fn make_cached_image(len: usize) -> CachedImage {
    CachedImage {
        bytes: Arc::new(vec![0xAB; len]),
        mime: "image/jpeg",
        is_original_bytes: false,
    }
}

// ============================================================================
// 1. Symlink & TOCTOU Matrix
// ============================================================================

#[cfg(unix)]
mod symlink_matrix {
    use super::*;
    use rapidselect_lib::sidecar::{
        SidecarSummary, get_darktable_xmp_path, update_flag, update_rating,
    };
    use std::os::unix::fs::symlink;

    #[test]
    fn symlink_source_pointing_outside_is_rejected_for_copy_move_and_symlink() {
        let root = TempDir::new("symlink_src");
        let opened = root.path().join("opened");
        let outside = root.path().join("outside");
        fs::create_dir_all(&opened).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_secret = outside.join("secret.arw");
        let original_bytes = b"confidential-outside-file-bytes";
        fs::write(&outside_secret, original_bytes).unwrap();

        let symlink_in_opened = opened.join("escape.arw");
        symlink(&outside_secret, &symlink_in_opened).unwrap();
        let symlink_str = symlink_in_opened.to_string_lossy().into_owned();

        for (action, target_name) in [
            (BatchAction::Copy, "out_copy"),
            (BatchAction::Move, "out_move"),
            (BatchAction::Symlink, "out_symlink"),
        ] {
            let res = execute_batch_action(
                &opened,
                std::slice::from_ref(&symlink_str),
                target_name,
                action,
                true,
            )
            .expect("batch call should skip symlink sources cleanly");

            assert_eq!(
                res.processed, 0,
                "symlink source must not be processed for {action:?}"
            );
            assert_eq!(
                res.skipped, 1,
                "symlink source must be skipped for {action:?}"
            );
            assert!(res.succeeded_paths.is_empty());

            let target_dir = opened.join(target_name);
            let entries: Vec<_> = fs::read_dir(&target_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert!(
                entries.is_empty(),
                "target directory must remain empty for rejected symlink source ({action:?}), found {entries:?}"
            );
            assert!(
                fs::symlink_metadata(&symlink_in_opened)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink source must remain untouched after {action:?}"
            );
            assert_eq!(
                fs::read(&outside_secret).unwrap(),
                original_bytes,
                "outside file must never be modified or deleted by {action:?}"
            );
        }
    }

    #[test]
    fn symlink_sidecars_attached_to_regular_image_are_rejected_without_touching_outside_target() {
        let root = TempDir::new("symlink_sidecar_batch");
        let opened = root.path().join("opened");
        let outside = root.path().join("outside");
        fs::create_dir_all(&opened).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let img = opened.join("DSC0010.ARW");
        fs::write(&img, b"regular-image-bytes").unwrap();

        let outside_rrdata = outside.join("outside.rrdata");
        let outside_xmp = outside.join("outside.xmp");
        fs::write(&outside_rrdata, br#"{"version":1,"flag":"pick"}"#).unwrap();
        fs::write(&outside_xmp, b"<x:xmpmeta/>").unwrap();

        symlink(&outside_rrdata, get_sidecar_path(&img)).unwrap();
        symlink(&outside_xmp, get_xmp_path(&img)).unwrap();

        let img_str = img.to_string_lossy().into_owned();
        let res = execute_batch_action(
            &opened,
            std::slice::from_ref(&img_str),
            "exported",
            BatchAction::Move,
            true,
        )
        .unwrap();

        assert_eq!(res.processed, 1);
        assert_eq!(res.sidecars_processed, 0);
        assert!(res.skipped >= 2);
        assert!(
            res.failed_paths.len() >= 2,
            "symlink sidecars must be reported as failed: {:?}",
            res.failed_paths
        );

        let exported_dir = opened.join("exported");
        assert!(exported_dir.join("DSC0010.ARW").exists());
        assert!(fs::symlink_metadata(exported_dir.join("DSC0010.ARW.rrdata")).is_err());
        assert!(fs::symlink_metadata(exported_dir.join("DSC0010.xmp")).is_err());
        assert_eq!(
            fs::read(&outside_rrdata).unwrap(),
            br#"{"version":1,"flag":"pick"}"#
        );
        assert_eq!(fs::read(&outside_xmp).unwrap(), b"<x:xmpmeta/>");
    }

    #[test]
    fn symlink_destination_directory_and_traversal_targets_fail_closed() {
        let root = TempDir::new("symlink_dst_dir");
        let opened = root.path().join("opened");
        let outside = root.path().join("outside");
        fs::create_dir_all(&opened).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let img = opened.join("IMG_001.JPG");
        fs::write(&img, b"jpeg-source-bytes").unwrap();
        let img_str = img.to_string_lossy().into_owned();

        let rel_symlink = opened.join("linked_dest");
        symlink(&outside, &rel_symlink).unwrap();

        let abs_symlink = root.path().join("abs_linked_dest");
        symlink(&outside, &abs_symlink).unwrap();
        let abs_symlink_str = abs_symlink.to_string_lossy().into_owned();

        for target in [
            "linked_dest",
            "linked_dest/nested",
            "../outside",
            abs_symlink_str.as_str(),
        ] {
            for action in [BatchAction::Copy, BatchAction::Move, BatchAction::Symlink] {
                let err = execute_batch_action(
                    &opened,
                    std::slice::from_ref(&img_str),
                    target,
                    action,
                    true,
                )
                .expect_err("symlink or traversal destination directory must fail closed");
                assert!(
                    !err.to_string().is_empty(),
                    "error must explain rejected destination {target}"
                );
            }
        }

        // Source file must remain intact and outside dir must remain completely empty.
        assert_eq!(fs::read(&img).unwrap(), b"jpeg-source-bytes");
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside directory must remain completely untouched"
        );
    }

    #[test]
    fn preexisting_destination_dangling_symlink_is_never_followed_or_clobbered() {
        let root = TempDir::new("dst_dangling_symlink");
        let opened = root.path().join("opened");
        let target_dir = opened.join("picks");
        let outside = root.path().join("outside");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let src = opened.join("FRAME_01.JPG");
        fs::write(&src, b"frame-01-bytes").unwrap();

        let forbidden_target = outside.join("must_not_be_created.jpg");
        let dangling_dst = target_dir.join("FRAME_01.JPG");
        symlink(&forbidden_target, &dangling_dst).unwrap();

        let res = execute_batch_action(
            &opened,
            &[src.to_string_lossy().into_owned()],
            "picks",
            BatchAction::Copy,
            false,
        )
        .unwrap();

        assert_eq!(res.processed, 1);
        assert!(
            !forbidden_target.exists(),
            "dangling symlink target must never be created"
        );
        assert!(
            fs::symlink_metadata(&dangling_dst)
                .unwrap()
                .file_type()
                .is_symlink(),
            "pre-existing destination symlink must not be clobbered"
        );
        assert_eq!(
            fs::read(target_dir.join("FRAME_01_1.JPG")).unwrap(),
            b"frame-01-bytes"
        );
    }

    #[test]
    fn dangling_symlink_rrdata_and_xmp_sidecars_fail_closed_without_creating_targets() {
        let root = TempDir::new("dangling_sidecars");
        let opened = root.path().join("opened");
        let outside = root.path().join("outside");
        fs::create_dir_all(&opened).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let img = opened.join("SHOT_001.ARW");
        fs::write(&img, b"synthetic-raw-bytes").unwrap();

        let rrdata_link = get_sidecar_path(&img);
        let xmp_link = get_xmp_path(&img);
        let dt_xmp_link = get_darktable_xmp_path(&img);

        let outside_rrdata_target = outside.join("dangling_target.rrdata");
        let outside_xmp_target = outside.join("dangling_target.xmp");
        let outside_dt_xmp_target = outside.join("dangling_target_dt.xmp");

        symlink(&outside_rrdata_target, &rrdata_link).unwrap();
        symlink(&outside_xmp_target, &xmp_link).unwrap();
        symlink(&outside_dt_xmp_target, &dt_xmp_link).unwrap();

        assert!(
            read_sidecar(&rrdata_link).is_err(),
            "reading dangling .rrdata symlink must fail closed"
        );
        assert!(
            update_flag(&img, Some(ImageFlag::Pick)).is_err(),
            "updating flag through dangling .rrdata symlink must fail closed"
        );
        assert!(
            update_rating(&img, 5).is_err(),
            "updating rating through dangling .rrdata symlink must fail closed"
        );
        assert!(
            !outside_rrdata_target.exists(),
            "dangling .rrdata symlink target must NOT be created"
        );

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: Some("green".to_string()),
            has_edits: false,
            series_tags: vec!["series:hdr:grp1".to_string()],
        };
        assert!(
            sync_summary_to_xmp(&img, &summary).is_err(),
            "syncing to dangling .xmp symlinks must fail closed"
        );
        assert!(
            read_xmp_summary(&img).is_none(),
            "reading dangling .xmp symlink must fail closed"
        );
        assert!(
            !outside_xmp_target.exists(),
            "dangling standard .xmp symlink target must NOT be created"
        );
        assert!(
            !outside_dt_xmp_target.exists(),
            "dangling darktable .xmp symlink target must NOT be created"
        );

        // Symlinked image file itself must also be rejected by sidecar writers.
        let real_outside_img = outside.join("REAL.ARW");
        fs::write(&real_outside_img, b"real-outside").unwrap();
        let symlink_img = opened.join("LINKED.ARW");
        symlink(&real_outside_img, &symlink_img).unwrap();

        assert!(update_flag(&symlink_img, Some(ImageFlag::Pick)).is_err());
        assert!(sync_summary_to_xmp(&symlink_img, &summary).is_err());
        assert!(fs::symlink_metadata(get_sidecar_path(&symlink_img)).is_err());
        assert!(fs::symlink_metadata(get_xmp_path(&symlink_img)).is_err());
    }
}

#[test]
fn preexisting_destination_file_and_sidecar_collisions_never_clobber_existing_data() {
    let root = TempDir::new("dst_collision");
    let opened = root.path().join("opened");
    let target_dir = opened.join("selected");
    fs::create_dir_all(&target_dir).unwrap();

    // Case A: Pre-existing destination media file collision -> auto-suffix without clobbering.
    let src_a = opened.join("IMG_100.JPG");
    fs::write(&src_a, b"new-image-a").unwrap();
    let existing_a = target_dir.join("IMG_100.JPG");
    fs::write(&existing_a, b"preexisting-sentinel-a").unwrap();

    let res_a = execute_batch_action(
        &opened,
        &[src_a.to_string_lossy().into_owned()],
        "selected",
        BatchAction::Copy,
        false,
    )
    .unwrap();
    assert_eq!(res_a.processed, 1);
    assert_eq!(fs::read(&existing_a).unwrap(), b"preexisting-sentinel-a");
    assert_eq!(
        fs::read(target_dir.join("IMG_100_1.JPG")).unwrap(),
        b"new-image-a"
    );

    // Case B: Pre-existing destination sidecar collision -> fails closed on sidecar without clobbering.
    let src_b = opened.join("IMG_200.ARW");
    let src_b_rr = get_sidecar_path(&src_b);
    let src_b_xmp = get_xmp_path(&src_b);
    fs::write(&src_b, b"new-raw-b").unwrap();
    fs::write(&src_b_rr, br#"{"version":1,"flag":"pick","rating":5}"#).unwrap();
    fs::write(&src_b_xmp, b"<x:xmpmeta>new-xmp</x:xmpmeta>").unwrap();

    let existing_b_rr = target_dir.join("IMG_200.ARW.rrdata");
    let existing_b_xmp = target_dir.join("IMG_200.xmp");
    fs::write(
        &existing_b_rr,
        br#"{"version":1,"flag":"reject","rating":1}"#,
    )
    .unwrap();
    fs::write(
        &existing_b_xmp,
        b"<x:xmpmeta>existing-xmp-sentinel</x:xmpmeta>",
    )
    .unwrap();

    let res_b = execute_batch_action(
        &opened,
        &[src_b.to_string_lossy().into_owned()],
        "selected",
        BatchAction::Copy,
        true,
    )
    .unwrap();
    assert_eq!(res_b.processed, 1);
    assert_eq!(res_b.sidecars_processed, 0);
    assert_eq!(res_b.skipped, 2);
    assert_eq!(res_b.failed_paths.len(), 2);
    assert_eq!(
        fs::read(&existing_b_rr).unwrap(),
        br#"{"version":1,"flag":"reject","rating":1}"#,
        "pre-existing destination .rrdata must never be clobbered"
    );
    assert_eq!(
        fs::read(&existing_b_xmp).unwrap(),
        b"<x:xmpmeta>existing-xmp-sentinel</x:xmpmeta>",
        "pre-existing destination .xmp must never be clobbered"
    );
}

// ============================================================================
// 2. Two Parallel Writers (Sidecars & Batch Move)
// ============================================================================

#[test]
fn parallel_sidecar_writers_produce_valid_rrdata_and_xmp_with_no_leftover_tmp_files() {
    let root = TempDir::new("parallel_sidecars");
    let img = root.path().join("BURST_0042.ARW");
    fs::write(&img, b"synthetic-raw-payload").unwrap();

    let rrdata_path = get_sidecar_path(&img);
    let xmp_path = get_xmp_path(&img);

    // Seed pre-existing RapidRAW edits & third-party XMP data that both concurrent writers must preserve.
    fs::write(
        &rrdata_path,
        r#"{"version":1,"rating":0,"adjustments":{"exposure":0.75},"customEditor":"rapidraw"}"#,
    )
    .unwrap();
    fs::write(
        &xmp_path,
        r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmlns:xmpDM="http://ns.adobe.com/xmp/1.0/DynamicMedia/"
   xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
   xmlns:dc="http://purl.org/dc/elements/1.1/"
   crs:Exposure2012="+0.50">
   <dc:subject>
    <rdf:Bag>
     <rdf:li>landscape</rdf:li>
    </rdf:Bag>
   </dc:subject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>
"#,
    )
    .unwrap();

    const ITERATIONS: usize = 30;
    let barrier = Arc::new(Barrier::new(2));

    let img_t1 = img.clone();
    let b1 = Arc::clone(&barrier);
    let t1 = thread::spawn(move || {
        b1.wait();
        for i in 0..ITERATIONS {
            let flag = match i % 3 {
                0 => Some(ImageFlag::Pick),
                1 => Some(ImageFlag::Reject),
                _ => None,
            };
            let rating = ((i % 5) + 1) as u8;
            let summary = update_sidecar(&img_t1, |meta| {
                meta.flag = flag;
                meta.rating = rating;
            })
            .expect("thread 1 .rrdata update must succeed");
            sync_summary_to_xmp(&img_t1, &summary).expect("thread 1 .xmp sync must succeed");
        }
    });

    let img_t2 = img.clone();
    let b2 = Arc::clone(&barrier);
    let t2 = thread::spawn(move || {
        let colors = [
            Some("red"),
            Some("yellow"),
            Some("green"),
            Some("blue"),
            Some("purple"),
        ];
        b2.wait();
        for i in 0..ITERATIONS {
            let color = colors[i % colors.len()];
            let series_tag = format!("series:hdr:grp_{}", i % 4);
            let summary = update_sidecar(&img_t2, |meta| {
                set_color_label(meta, color);
                assert!(set_series_tag(meta, &series_tag));
            })
            .expect("thread 2 .rrdata update must succeed");
            sync_summary_to_xmp(&img_t2, &summary).expect("thread 2 .xmp sync must succeed");
        }
    });

    t1.join().expect("thread 1 panicked");
    t2.join().expect("thread 2 panicked");

    // Verify .rrdata is strictly valid JSON, parses cleanly, and preserved edits + custom fields.
    let rrdata_raw = fs::read_to_string(&rrdata_path).expect("read final .rrdata");
    let rrdata_json: serde_json::Value =
        serde_json::from_str(&rrdata_raw).expect("final .rrdata must be valid JSON");
    assert_eq!(rrdata_json["adjustments"]["exposure"], 0.75);
    assert_eq!(rrdata_json["customEditor"], "rapidraw");

    let parsed_meta = read_sidecar(&rrdata_path)
        .expect("read_sidecar must parse cleanly")
        .expect(".rrdata must exist");
    assert!(parsed_meta.has_edits());
    assert!((1..=5).contains(&parsed_meta.rating));
    let final_summary = parsed_meta.summary();
    assert!(final_summary.color_label.is_some());
    assert!(!final_summary.series_tags.is_empty());

    // Verify .xmp is strictly valid XML, parses cleanly, and preserved third-party fields.
    let xmp_raw = fs::read_to_string(&xmp_path).expect("read final .xmp");
    assert!(
        xmp_raw.contains("crs:Exposure2012=\"+0.50\""),
        "third-party Camera Raw attribute must be preserved"
    );
    assert!(
        xmp_raw.contains("<rdf:li>landscape</rdf:li>"),
        "existing non-series dc:subject keyword must be preserved"
    );
    let parsed_xmp = read_xmp_summary(&img).expect("final .xmp must parse cleanly as valid XML");
    assert!(parsed_xmp.rating <= 5);

    // Verify zero leftover atomic-write temporary files in the folder.
    let leftover_tmps: Vec<String> = fs::read_dir(root.path())
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_string_lossy().into_owned();
            name.contains(".tmp.").then_some(name)
        })
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "no leftover .tmp.* files may remain after parallel writes, found {leftover_tmps:?}"
    );
}

#[test]
fn parallel_batch_moves_with_distinct_and_colliding_files_preserve_all_data_without_overwrites() {
    let root = TempDir::new("parallel_batch_move");
    let base = root.path().join("session");
    let sub_a = base.join("card_a");
    let sub_b = base.join("card_b");
    fs::create_dir_all(&sub_a).unwrap();
    fs::create_dir_all(&sub_b).unwrap();

    const DISTINCT_PER_THREAD: usize = 10;
    const COLLIDING_PAIRS: usize = 6;

    let mut paths_a = Vec::new();
    let mut paths_b = Vec::new();

    for i in 0..DISTINCT_PER_THREAD {
        let fa = sub_a.join(format!("A_{i:02}.JPG"));
        fs::write(&fa, format!("distinct-a-{i}")).unwrap();
        paths_a.push(fa.to_string_lossy().into_owned());

        let fb = sub_b.join(format!("B_{i:02}.JPG"));
        fs::write(&fb, format!("distinct-b-{i}")).unwrap();
        paths_b.push(fb.to_string_lossy().into_owned());
    }

    for i in 0..COLLIDING_PAIRS {
        let ca = sub_a.join(format!("SHARED_{i:02}.JPG"));
        fs::write(&ca, format!("collide-a-{i}")).unwrap();
        fs::write(
            get_sidecar_path(&ca),
            format!(r#"{{"version":1,"flag":"pick","rating":{}}}"#, (i % 5) + 1),
        )
        .unwrap();
        paths_a.push(ca.to_string_lossy().into_owned());

        let cb = sub_b.join(format!("SHARED_{i:02}.JPG"));
        fs::write(&cb, format!("collide-b-{i}")).unwrap();
        fs::write(
            get_sidecar_path(&cb),
            format!(
                r#"{{"version":1,"flag":"reject","rating":{}}}"#,
                (i % 5) + 1
            ),
        )
        .unwrap();
        paths_b.push(cb.to_string_lossy().into_owned());
    }

    let barrier = Arc::new(Barrier::new(2));

    let base_a = base.clone();
    let b1 = Arc::clone(&barrier);
    let t1 = thread::spawn(move || {
        b1.wait();
        execute_batch_action(&base_a, &paths_a, "merged_picks", BatchAction::Move, true)
    });

    let base_b = base.clone();
    let b2 = Arc::clone(&barrier);
    let t2 = thread::spawn(move || {
        b2.wait();
        execute_batch_action(&base_b, &paths_b, "merged_picks", BatchAction::Move, true)
    });

    let res_a = t1
        .join()
        .expect("move thread A panicked")
        .expect("move thread A must succeed");
    let res_b = t2
        .join()
        .expect("move thread B panicked")
        .expect("move thread B must succeed");

    let expected_per_thread = DISTINCT_PER_THREAD + COLLIDING_PAIRS;
    assert_eq!(res_a.processed, expected_per_thread);
    assert_eq!(res_b.processed, expected_per_thread);
    assert_eq!(res_a.sidecars_processed, COLLIDING_PAIRS);
    assert_eq!(res_b.sidecars_processed, COLLIDING_PAIRS);
    assert_eq!(res_a.skipped, 0);
    assert_eq!(res_b.skipped, 0);
    assert!(res_a.failed_paths.is_empty());
    assert!(res_b.failed_paths.is_empty());

    let target_dir = base.join("merged_picks");

    // Verify all 20 distinct files arrived with exact contents.
    for i in 0..DISTINCT_PER_THREAD {
        assert_eq!(
            fs::read_to_string(target_dir.join(format!("A_{i:02}.JPG"))).unwrap(),
            format!("distinct-a-{i}")
        );
        assert_eq!(
            fs::read_to_string(target_dir.join(format!("B_{i:02}.JPG"))).unwrap(),
            format!("distinct-b-{i}")
        );
    }

    // Verify every colliding pair produced both base and `_1` files with exact payloads and matching sidecars.
    for i in 0..COLLIDING_PAIRS {
        let p0 = target_dir.join(format!("SHARED_{i:02}.JPG"));
        let p1 = target_dir.join(format!("SHARED_{i:02}_1.JPG"));
        let content0 = fs::read_to_string(&p0).expect("colliding base file must exist");
        let content1 = fs::read_to_string(&p1).expect("colliding suffixed file must exist");

        let observed: HashSet<String> = [content0.clone(), content1.clone()].into_iter().collect();
        let expected: HashSet<String> = [format!("collide-a-{i}"), format!("collide-b-{i}")]
            .into_iter()
            .collect();
        assert_eq!(
            observed, expected,
            "colliding pair {i} must preserve both payloads without silent overwrite"
        );

        let mut flag_by_payload: HashMap<String, Option<ImageFlag>> = HashMap::new();
        for (path, payload) in [(p0, content0), (p1, content1)] {
            let meta = read_sidecar(&get_sidecar_path(&path))
                .expect("moved sidecar must parse")
                .expect("moved sidecar must exist");
            flag_by_payload.insert(payload, meta.flag);
        }
        assert_eq!(
            flag_by_payload[&format!("collide-a-{i}")],
            Some(ImageFlag::Pick)
        );
        assert_eq!(
            flag_by_payload[&format!("collide-b-{i}")],
            Some(ImageFlag::Reject)
        );
    }

    // Source subdirectories must be completely emptied after Move.
    assert!(fs::read_dir(&sub_a).unwrap().next().is_none());
    assert!(fs::read_dir(&sub_b).unwrap().next().is_none());
}

// ============================================================================
// 3. Oversized Files, Decompression Bombs, Corrupt RAWs & Cache Budgets
// ============================================================================

#[test]
fn oversized_standard_image_and_bounded_reader_fail_closed_without_oom() {
    let root = TempDir::new("oversized_img");

    // 1. Sparse JPEG exceeding MAX_STANDARD_IMAGE_BYTES (256 MiB + 1 byte)
    let huge_jpg = root.path().join("HUGE.JPG");
    {
        let mut f = File::create(&huge_jpg).unwrap();
        f.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        f.set_len(MAX_STANDARD_IMAGE_BYTES + 1).unwrap();
    }

    let bounded_err = read_bounded_file(&huge_jpg, MAX_STANDARD_IMAGE_BYTES)
        .expect_err("file larger than MAX_STANDARD_IMAGE_BYTES must be rejected");
    assert!(
        bounded_err.to_string().contains("exceeds safety limit"),
        "unexpected error: {bounded_err}"
    );

    let cache = PreviewCache::new();
    let huge_str = huge_jpg.to_string_lossy().into_owned();
    let preview_err = cache
        .get_preview(&huge_str)
        .err()
        .expect("PreviewCache::get_preview must reject oversized standard image");
    assert!(
        preview_err.to_string().contains("exceeds safety limit"),
        "unexpected preview error: {preview_err}"
    );

    // 2. Exact boundary checks for read_bounded_file with real written bytes
    let exact = root.path().join("exact_1k.bin");
    fs::write(&exact, vec![0x42u8; 1024]).unwrap();
    assert_eq!(read_bounded_file(&exact, 1024).unwrap().len(), 1024);
    assert!(read_bounded_file(&exact, 1023).is_err());
}

#[test]
fn synthetic_png_decompression_bomb_is_rejected_before_allocation() {
    // 25000x25000 RGB PNG exceeds MAX_DECODE_DIM (24000) and MAX_DECODE_PIXELS (250 MP)
    let bomb_25k = make_synthetic_png_header(25_000, 25_000, 2);
    assert!(
        decode_image_bounded(&bomb_25k, None).is_err(),
        "25000x25000 PNG must be rejected by guessed-format bounded decode"
    );
    assert!(
        decode_image_bounded(&bomb_25k, Some(image::ImageFormat::Png)).is_err(),
        "25000x25000 PNG must be rejected by explicit-format bounded decode"
    );

    // 16000x16000 8-bit grayscale (256 MP > 250 MP MAX_DECODE_PIXELS)
    let bomb_pixels = make_synthetic_png_header(16_000, 16_000, 0);
    let err = decode_image_bounded(&bomb_pixels, Some(image::ImageFormat::Png))
        .expect_err("16000x16000 PNG exceeding MAX_DECODE_PIXELS must be rejected");
    assert!(
        err.to_string().contains("exceeds safety limit"),
        "unexpected error: {err}"
    );

    // End-to-end through PreviewCache::get_thumb on disk
    let root = TempDir::new("png_bomb_thumb");
    let bomb_path = root.path().join("BOMB.PNG");
    fs::write(&bomb_path, &bomb_25k).unwrap();
    let cache = PreviewCache::new();
    assert!(
        cache.get_thumb(&bomb_path.to_string_lossy()).is_err(),
        "PreviewCache::get_thumb must reject PNG decompression bomb cleanly"
    );
}

#[test]
fn synthetic_raf_oversized_and_non_jpeg_magic_raws_fail_closed_before_allocation() {
    let root = TempDir::new("raw_header_bounds");

    // 1. Fuji RAF claiming 100 MiB embedded JPEG (> 32 MiB cap)
    let raf_100m = root.path().join("DSCF_100M.RAF");
    {
        let mut hdr = vec![0u8; 0x104];
        hdr[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        hdr[0x54..0x58].copy_from_slice(&(0x100u32).to_be_bytes());
        hdr[0x58..0x5C].copy_from_slice(&(100u32 * 1024 * 1024).to_be_bytes());
        hdr[0x100..0x104].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        let mut f = File::create(&raf_100m).unwrap();
        f.write_all(&hdr).unwrap();
        f.set_len(105 * 1024 * 1024).unwrap();
    }
    assert!(extract_embedded_jpeg_with_orientation(&raf_100m).is_none());
    assert!(extract_raw_thumb_with_orientation(&raf_100m, 3_000).is_none());

    let cache = PreviewCache::new();
    assert!(
        cache.get_preview(&raf_100m.to_string_lossy()).is_err(),
        "PreviewCache::get_preview must fail closed on 100 MiB RAF header"
    );

    // 2. Fuji RAF claiming valid 16 MiB length but pointing to non-JPEG magic
    let raf_bad_magic = root.path().join("DSCF_BADMAGIC.RAF");
    {
        let mut hdr = vec![0u8; 0x104];
        hdr[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        hdr[0x54..0x58].copy_from_slice(&(0x100u32).to_be_bytes());
        hdr[0x58..0x5C].copy_from_slice(&(16u32 * 1024 * 1024).to_be_bytes());
        hdr[0x100..0x104].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let mut f = File::create(&raf_bad_magic).unwrap();
        f.write_all(&hdr).unwrap();
        f.set_len(17 * 1024 * 1024).unwrap();
    }
    assert!(extract_embedded_jpeg_with_orientation(&raf_bad_magic).is_none());
    assert!(extract_raw_thumb_with_orientation(&raf_bad_magic, 25_000).is_none());

    // 3. Synthetic TIFF/ARW claiming a 3 MiB span (past 2 MiB metadata read cap) with non-JPEG magic
    let tiff_bad_magic = root.path().join("DSC_BADMAGIC.ARW");
    {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 with 2 entries: 0x0201 (offset = 50), 0x0202 (length = 3 MiB)
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&50u32.to_le_bytes());
        tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(3u32 * 1024 * 1024).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), 38);
        // Pad to offset 50 and write non-JPEG magic bytes
        tiff.resize(50, 0);
        tiff.extend_from_slice(&[0x89, b'P', b'N', b'G']);

        let mut f = File::create(&tiff_bad_magic).unwrap();
        f.write_all(&tiff).unwrap();
        f.set_len(4 * 1024 * 1024).unwrap();
    }
    assert!(extract_embedded_jpeg_with_orientation(&tiff_bad_magic).is_none());
    assert!(extract_raw_thumb_with_orientation(&tiff_bad_magic, 25_000).is_none());
}

#[test]
fn preview_cache_enforces_byte_budget_eviction_and_over_budget_rejection() {
    let cache = PreviewCache::new();
    const ONE_MIB: usize = 1024 * 1024;
    // Strip tier byte budget is 24 MiB (`STRIP_MAX_BYTES = 24 * 1024 * 1024`).
    const OVER_STRIP_BUDGET: usize = 25 * ONE_MIB;

    // 1. Over-budget single entry is rejected without disturbing existing entries.
    cache.put_cached(
        ProtocolKind::Strip,
        "keep".to_string(),
        make_cached_image(ONE_MIB),
    );
    cache.put_cached(
        ProtocolKind::Strip,
        "too-big".to_string(),
        make_cached_image(OVER_STRIP_BUDGET),
    );
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "too-big")
            .is_none(),
        "single entry exceeding strip byte budget must never be cached"
    );
    assert!(
        cache.try_get_cached(ProtocolKind::Strip, "keep").is_some(),
        "rejected over-budget insert must not evict existing healthy entries"
    );

    // 2. Overwriting an existing key with an over-budget value drops the old entry cleanly.
    cache.put_cached(
        ProtocolKind::Strip,
        "keep".to_string(),
        make_cached_image(OVER_STRIP_BUDGET),
    );
    assert!(
        cache.try_get_cached(ProtocolKind::Strip, "keep").is_none(),
        "overwriting existing key with over-budget value must leave key absent"
    );

    // 3. LRU eviction keeps resident bytes within the 24 MiB budget across 30 x 1 MiB inserts.
    for i in 0..30usize {
        cache.put_cached(
            ProtocolKind::Strip,
            format!("entry-{i:02}"),
            make_cached_image(ONE_MIB),
        );
    }

    for i in 0..6usize {
        assert!(
            cache
                .try_get_cached(ProtocolKind::Strip, &format!("entry-{i:02}"))
                .is_none(),
            "oldest LRU entry-{i:02} should have been evicted"
        );
    }

    // Touch entry-06 (currently LRU among surviving 24 entries) so it becomes MRU.
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "entry-06")
            .is_some()
    );
    for i in 7..30usize {
        assert!(
            cache
                .try_get_cached(ProtocolKind::Strip, &format!("entry-{i:02}"))
                .is_some(),
            "recent entry-{i:02} should still be resident"
        );
    }

    // Note: the loop above touched 07..29 after 06, so 06 is now LRU again; touch 06 once more
    // to explicitly verify MRU promotion before inserting entry-30.
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "entry-06")
            .is_some()
    );
    cache.put_cached(
        ProtocolKind::Strip,
        "entry-30".to_string(),
        make_cached_image(ONE_MIB),
    );
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "entry-06")
            .is_some(),
        "MRU-promoted entry-06 must survive budget eviction"
    );
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "entry-07")
            .is_none(),
        "next LRU entry-07 must be evicted when entry-30 arrives"
    );
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "entry-30")
            .is_some()
    );

    // 4. Generation fencing after clear() rejects stale fills cleanly.
    let old_gen = cache.current_generation();
    cache.clear();
    assert!(cache.current_generation() > old_gen);
    assert!(
        cache
            .try_get_cached(ProtocolKind::Strip, "entry-30")
            .is_none()
    );
    assert!(!cache.put_cached_if_generation(
        ProtocolKind::Strip,
        "stale".to_string(),
        make_cached_image(1024),
        old_gen,
    ));
    assert!(cache.try_get_cached(ProtocolKind::Strip, "stale").is_none());
}
