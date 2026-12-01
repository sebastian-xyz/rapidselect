use anyhow::{Context, Result, bail};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::sidecar::rrdata::{SERIES_TAG_PREFIX, lock_path, parse_series_tag, write_file_atomic};
use crate::sidecar::{ImageFlag, SidecarSummary};

static RE_RATING_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\s*\bxmp:Rating=(?:"[^"]*"|'[^']*')"#).unwrap());
static RE_RATING_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\s*<xmp:Rating>[^<]*</xmp:Rating>").unwrap());
static RE_LABEL_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\s*\bxmp:Label=(?:"[^"]*"|'[^']*')"#).unwrap());
static RE_LABEL_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\s*<xmp:Label>[^<]*</xmp:Label>").unwrap());
static RE_PICK_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\s*\bxmpDM:pick=(?:"[^"]*"|'[^']*')"#).unwrap());
static RE_GOOD_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\s*\bxmpDM:good=(?:"[^"]*"|'[^']*')"#).unwrap());
static RE_RDF_DESC_OPEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(<((?:[A-Za-z_][\w.-]*:)?Description)\b[^>]*?)(/?>)").unwrap());

static RE_READ_RATING_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bxmp:Rating=(?:"([^"]*)"|'([^']*)')"#).unwrap());
static RE_READ_RATING_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<xmp:Rating>([^<]*)</xmp:Rating>").unwrap());
static RE_READ_LABEL_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bxmp:Label=(?:"([^"]*)"|'([^']*)')"#).unwrap());
static RE_READ_LABEL_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<xmp:Label>([^<]*)</xmp:Label>").unwrap());
static RE_READ_PICK_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bxmpDM:pick=(?:"([^"]*)"|'([^']*)')"#).unwrap());
static RE_DC_SUBJECT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<dc:subject\b[^>]*>.*?</dc:subject>").unwrap());
static RE_RDF_LI_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<rdf:li\b[^>]*>([^<]*)</rdf:li>").unwrap());
static RE_RDF_DESC_CLOSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</(?:[A-Za-z_][\w.-]*:)?Description>").unwrap());

/// Standard XMP sidecar path: `<stem>.xmp` (compatible with RapidRAW XMP Sync, Lightroom, Bridge).
pub fn get_xmp_path(image_path: &Path) -> PathBuf {
    image_path.with_extension("xmp")
}

/// Alternate darktable-style XMP path: `<filename>.<ext>.xmp`.
pub fn get_darktable_xmp_path(image_path: &Path) -> PathBuf {
    let mut name = image_path.file_name().unwrap_or_default().to_os_string();
    name.push(".xmp");
    image_path.with_file_name(name)
}

/// Prefers an already-existing darktable XMP if standard `<stem>.xmp` does not exist.
pub fn resolve_xmp_path(image_path: &Path) -> PathBuf {
    let standard = get_xmp_path(image_path);
    if standard.exists() {
        return standard;
    }
    let dt = get_darktable_xmp_path(image_path);
    if dt.exists() {
        return dt;
    }
    standard
}

fn color_to_xmp_label(color: &str) -> Option<&'static str> {
    match color.to_ascii_lowercase().as_str() {
        "red" => Some("Red"),
        "yellow" => Some("Yellow"),
        "green" => Some("Green"),
        "blue" => Some("Blue"),
        "purple" => Some("Purple"),
        _ => None,
    }
}

fn xmp_label_to_color(label: &str) -> Option<String> {
    match label.trim().to_ascii_lowercase().as_str() {
        "red" | "rot" => Some("red".to_string()),
        "yellow" | "gelb" => Some("yellow".to_string()),
        "green" | "grün" | "gruen" => Some("green".to_string()),
        "blue" | "blau" => Some("blue".to_string()),
        "purple" | "lila" | "violet" => Some("purple".to_string()),
        _ => None,
    }
}

fn first_group<'a>(caps: regex::Captures<'a>) -> Option<&'a str> {
    caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str())
}

pub fn read_xmp_summary(image_path: &Path) -> Option<SidecarSummary> {
    let path = resolve_xmp_path(image_path);
    if !path.exists() {
        return None;
    }
    let content = fs::read_to_string(&path).ok()?;
    Some(parse_xmp_summary(&content))
}

pub fn parse_xmp_summary(content: &str) -> SidecarSummary {
    let mut summary = SidecarSummary::default();

    let rating_str = RE_READ_RATING_ATTR
        .captures(content)
        .and_then(first_group)
        .or_else(|| RE_READ_RATING_TAG.captures(content).and_then(first_group))
        .map(str::trim);

    if let Some(r_str) = rating_str
        && let Ok(val) = r_str.parse::<i32>()
    {
        if val < 0 {
            summary.flag = Some(ImageFlag::Reject);
        } else {
            summary.rating = (val as u8).min(5);
        }
    }

    if let Some(pick_str) = RE_READ_PICK_ATTR
        .captures(content)
        .and_then(first_group)
        .map(str::trim)
    {
        match pick_str {
            "1" => summary.flag = Some(ImageFlag::Pick),
            "-1" => summary.flag = Some(ImageFlag::Reject),
            _ => {}
        }
    }

    let label_str = RE_READ_LABEL_ATTR
        .captures(content)
        .and_then(first_group)
        .or_else(|| RE_READ_LABEL_TAG.captures(content).and_then(first_group));

    if let Some(lbl) = label_str {
        summary.color_label = xmp_label_to_color(lbl);
    }

    if let Some(subj) = RE_DC_SUBJECT_BLOCK.find(content) {
        let mut tags: Vec<String> = RE_RDF_LI_ITEM
            .captures_iter(subj.as_str())
            .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
            .filter(|t| parse_series_tag(t).is_some())
            .collect();
        tags.sort();
        tags.dedup();
        summary.series_tags = tags;
    }

    summary
}

fn build_xmp_attributes(summary: &SidecarSummary) -> String {
    let mut attrs = String::new();

    if summary.rating > 0 {
        attrs.push_str(&format!("\n   xmp:Rating=\"{}\"", summary.rating.min(5)));
    } else if summary.flag == Some(ImageFlag::Reject) {
        attrs.push_str("\n   xmp:Rating=\"-1\"");
    }

    match summary.flag {
        Some(ImageFlag::Pick) => {
            attrs.push_str("\n   xmpDM:pick=\"1\"");
            attrs.push_str("\n   xmpDM:good=\"true\"");
        }
        Some(ImageFlag::Reject) => {
            attrs.push_str("\n   xmpDM:pick=\"-1\"");
            attrs.push_str("\n   xmpDM:good=\"false\"");
        }
        None => {}
    }

    if let Some(ref color) = summary.color_label
        && let Some(xmp_lbl) = color_to_xmp_label(color)
    {
        attrs.push_str(&format!("\n   xmp:Label=\"{xmp_lbl}\""));
    }

    attrs
}

fn build_dc_subject_block(items: &[String]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n   <dc:subject>\n    <rdf:Bag>");
    for item in items {
        out.push_str(&format!("\n     <rdf:li>{item}</rdf:li>"));
    }
    out.push_str("\n    </rdf:Bag>\n   </dc:subject>");
    out
}

fn build_fresh_xmp(summary: &SidecarSummary) -> String {
    let attrs = build_xmp_attributes(summary);
    let has_series = !summary.series_tags.is_empty();
    let dc_ns = if has_series {
        "\n   xmlns:dc=\"http://purl.org/dc/elements/1.1/\""
    } else {
        ""
    };
    if has_series {
        let subj = build_dc_subject_block(&summary.series_tags);
        format!(
            r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmlns:xmpDM="http://ns.adobe.com/xmp/1.0/DynamicMedia/"{dc_ns}{attrs}>{subj}
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>
"#
        )
    } else {
        format!(
            r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmlns:xmpDM="http://ns.adobe.com/xmp/1.0/DynamicMedia/"{attrs}/>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>
"#
        )
    }
}

/// Synchronizes culling metadata (`flag`, `rating`, `color_label`, `series_tags`) to XMP non-destructively,
/// preserving all existing third-party namespaces, attributes, and non-series `dc:subject` keywords.
///
/// Safety guarantee: If an existing XMP file does not have a recognizable `<Description>` element,
/// this returns an error and leaves the original file completely untouched rather than overwriting it.
pub fn sync_summary_to_xmp(image_path: &Path, summary: &SidecarSummary) -> Result<()> {
    let xmp_path = resolve_xmp_path(image_path);
    let _guard = lock_path(&xmp_path);

    let is_empty_cull = summary.flag.is_none()
        && summary.rating == 0
        && summary.color_label.is_none()
        && summary.series_tags.is_empty();

    if !xmp_path.exists() {
        if is_empty_cull {
            return Ok(());
        }
        let fresh = build_fresh_xmp(summary);
        return write_file_atomic(&xmp_path, fresh.as_bytes());
    }

    let existing = fs::read_to_string(&xmp_path)
        .with_context(|| format!("Failed to read existing XMP {}", xmp_path.display()))?;

    if !RE_RDF_DESC_OPEN.is_match(&existing) {
        bail!(
            "Unrecognized XMP format in {} — file was not overwritten to protect existing metadata.",
            xmp_path.display()
        );
    }

    // Strip only the attributes/tags we own, keeping every other tag/namespace untouched
    let cleaned = RE_RATING_ATTR.replace_all(&existing, "");
    let cleaned = RE_RATING_TAG.replace_all(&cleaned, "");
    let cleaned = RE_LABEL_ATTR.replace_all(&cleaned, "");
    let cleaned = RE_LABEL_TAG.replace_all(&cleaned, "");
    let cleaned = RE_PICK_ATTR.replace_all(&cleaned, "");
    let cleaned = RE_GOOD_ATTR.replace_all(&cleaned, "");

    let writes_xmp_ns = summary.rating > 0
        || summary.flag == Some(ImageFlag::Reject)
        || summary.color_label.is_some();
    let has_dc_subject = RE_DC_SUBJECT_BLOCK.is_match(&cleaned);
    let need_dc_ns = !summary.series_tags.is_empty() && !cleaned.contains("xmlns:dc=");
    let mut inject = String::new();
    if writes_xmp_ns && !cleaned.contains("xmlns:xmp=") {
        inject.push_str("\n   xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"");
    }
    if !cleaned.contains("xmlns:xmpDM=") && summary.flag.is_some() {
        inject.push_str("\n   xmlns:xmpDM=\"http://ns.adobe.com/xmp/1.0/DynamicMedia/\"");
    }
    if need_dc_ns {
        inject.push_str("\n   xmlns:dc=\"http://purl.org/dc/elements/1.1/\"");
    }
    inject.push_str(&build_xmp_attributes(summary));

    let mut updated = if !summary.series_tags.is_empty() && !has_dc_subject {
        let subj = build_dc_subject_block(&summary.series_tags);
        RE_RDF_DESC_OPEN
            .replace(&cleaned, |caps: &regex::Captures| {
                if &caps[3] == "/>" {
                    format!("{}{}>{subj}\n  </{}>", &caps[1], inject, &caps[2])
                } else {
                    format!("{}{}{}", &caps[1], inject, &caps[3])
                }
            })
            .into_owned()
    } else {
        RE_RDF_DESC_OPEN
            .replace(&cleaned, |caps: &regex::Captures| {
                format!("{}{}{}", &caps[1], inject, &caps[3])
            })
            .into_owned()
    };

    if has_dc_subject {
        // Merge existing non-series dc:subject entries with our current series_tags
        let existing_non_series: Vec<String> = RE_DC_SUBJECT_BLOCK
            .find(&updated)
            .map(|m| {
                RE_RDF_LI_ITEM
                    .captures_iter(m.as_str())
                    .filter_map(|c| c.get(1).map(|v| v.as_str().trim().to_string()))
                    .filter(|t| !t.is_empty() && !t.starts_with(SERIES_TAG_PREFIX))
                    .collect()
            })
            .unwrap_or_default();
        let mut merged = existing_non_series;
        for st in &summary.series_tags {
            if !merged.contains(st) {
                merged.push(st.clone());
            }
        }
        let replacement = build_dc_subject_block(&merged);
        updated = RE_DC_SUBJECT_BLOCK
            .replace(
                &updated,
                regex::NoExpand(replacement.trim_start_matches('\n')),
            )
            .into_owned();
    } else if !summary.series_tags.is_empty() && !updated.contains("<dc:subject") {
        // Non-self-closing <rdf:Description> without an existing <dc:subject>
        let subj = build_dc_subject_block(&summary.series_tags);
        updated = RE_RDF_DESC_CLOSE
            .replace(&updated, |caps: &regex::Captures| {
                format!("{subj}\n  {}", &caps[0])
            })
            .into_owned();
    }

    write_file_atomic(&xmp_path, updated.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static XMP_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_xmp_{name}_{}_{}",
            std::process::id(),
            XMP_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_and_roundtrips_xmp_sidecar() {
        let dir = temp_dir("create");
        let img = dir.join("DSC09999.ARW");

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: Some("green".to_string()),
            has_edits: false,
            series_tags: vec!["series:hdr:20261130-143512-340-a3f9".to_string()],
        };
        sync_summary_to_xmp(&img, &summary).unwrap();

        let parsed = read_xmp_summary(&img).expect("XMP parsed");
        assert_eq!(parsed.flag, Some(ImageFlag::Pick));
        assert_eq!(parsed.rating, 4);
        assert_eq!(parsed.color_label.as_deref(), Some("green"));
        assert_eq!(
            parsed.series_tags,
            vec!["series:hdr:20261130-143512-340-a3f9".to_string()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_third_party_xmp_namespaces_and_single_quotes() {
        let dir = temp_dir("preserve");
        let img = dir.join("IMG_2026.CR3");
        let xmp = get_xmp_path(&img);

        let third_party = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
   xmlns:dc="http://purl.org/dc/elements/1.1/"
   crs:Exposure2012="+0.75"
   xmp:Rating='2'>
   <dc:subject><rdf:Bag><rdf:li>landscape</rdf:li></rdf:Bag></dc:subject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
        fs::write(&xmp, third_party).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 0,
            color_label: Some("red".to_string()),
            has_edits: false,
            series_tags: vec!["series:stack:20261130-150000-000-beef".to_string()],
        };
        sync_summary_to_xmp(&img, &summary).unwrap();

        let content = fs::read_to_string(&xmp).unwrap();
        assert!(content.contains(r#"crs:Exposure2012="+0.75""#));
        assert!(content.contains("<rdf:li>landscape</rdf:li>"));
        assert!(content.contains("<rdf:li>series:stack:20261130-150000-000-beef</rdf:li>"));
        assert!(!content.contains("xmp:Rating='2'"));
        assert!(content.contains(r#"xmp:Label="Red""#));
        assert!(content.contains(r#"xmpDM:pick="-1""#));

        let parsed = read_xmp_summary(&img).unwrap();
        assert_eq!(parsed.flag, Some(ImageFlag::Reject));
        assert_eq!(parsed.color_label.as_deref(), Some("red"));
        assert_eq!(
            parsed.series_tags,
            vec!["series:stack:20261130-150000-000-beef".to_string()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_to_overwrite_unrecognized_xmp_file() {
        let dir = temp_dir("unrecognized");
        let img = dir.join("DSC0005.NEF");
        let xmp = get_xmp_path(&img);
        let custom_xml = "<custom-metadata><note>do not destroy</note></custom-metadata>";
        fs::write(&xmp, custom_xml).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 5,
            color_label: None,
            has_edits: false,
            series_tags: Vec::new(),
        };
        assert!(sync_summary_to_xmp(&img, &summary).is_err());
        assert_eq!(fs::read_to_string(&xmp).unwrap(), custom_xml);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn updates_existing_darktable_xmp_in_place() {
        let dir = temp_dir("darktable");
        let img = dir.join("DSC0010.ARW");
        let dt_xmp = get_darktable_xmp_path(&img);
        fs::write(
            &dt_xmp,
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" darktable:xmp_version="5"/></rdf:RDF></x:xmpmeta>"#,
        )
        .unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 3,
            color_label: None,
            has_edits: false,
            series_tags: Vec::new(),
        };
        sync_summary_to_xmp(&img, &summary).unwrap();

        assert!(!get_xmp_path(&img).exists());
        let content = fs::read_to_string(&dt_xmp).unwrap();
        assert!(content.contains(r#"darktable:xmp_version="5""#));
        assert!(content.contains(r#"xmp:Rating="3""#));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_dollar_keywords_and_unprefixed_self_closing_description() {
        let dir = temp_dir("dollar_and_unprefixed_desc");
        let img = dir.join("DSC0099.ARW");
        fs::write(&img, b"fake raw").unwrap();

        // Case 1: Existing dc:subject containing `$1`, `$0`, `$&` must not be corrupted by regex expansion
        let xmp_dollar = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:dc="http://purl.org/dc/elements/1.1/">
   <dc:subject>
    <rdf:Bag>
     <rdf:li>Budget $100 &amp; $0/$1</rdf:li>
     <rdf:li>series:hdr:20260101-000000-000-0001</rdf:li>
    </rdf:Bag>
   </dc:subject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        let xmp_path = get_xmp_path(&img);
        fs::write(&xmp_path, xmp_dollar).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: None,
            has_edits: false,
            series_tags: vec!["series:hdr:20261130-120000-000-abcd".to_string()],
        };
        sync_summary_to_xmp(&img, &summary).unwrap();
        let after_dollar = fs::read_to_string(&xmp_path).unwrap();
        assert!(
            after_dollar.contains("<rdf:li>Budget $100 &amp; $0/$1</rdf:li>"),
            "existing $ keywords were corrupted:\n{after_dollar}"
        );
        assert!(after_dollar.contains("<rdf:li>series:hdr:20261130-120000-000-abcd</rdf:li>"));
        assert!(!after_dollar.contains("series:hdr:20260101-000000-000-0001"));

        // Case 2: Self-closing unprefixed `<Description .../>` must expand with `</Description>`
        let xmp_unprefixed = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <RDF xmlns="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <Description about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/"/>
 </RDF>
</x:xmpmeta>"#;
        fs::write(&xmp_path, xmp_unprefixed).unwrap();
        sync_summary_to_xmp(&img, &summary).unwrap();
        let after_unprefixed = fs::read_to_string(&xmp_path).unwrap();
        assert!(
            after_unprefixed.contains("</Description>"),
            "expected matching </Description> closing tag:\n{after_unprefixed}"
        );
        assert!(
            !after_unprefixed.contains("</rdf:Description>"),
            "mismatched </rdf:Description> inserted:\n{after_unprefixed}"
        );
        assert!(after_unprefixed.contains("<rdf:li>series:hdr:20261130-120000-000-abcd</rdf:li>"));

        let _ = fs::remove_dir_all(&dir);
    }
}
