use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::SystemTime;

use crate::sidecar::rrdata::{ensure_safe_sidecar_path, parse_series_tag, write_file_atomic};
use crate::sidecar::{ImageFlag, SidecarSummary};

/// Maximum XMP sidecar file size we will read into memory (8 MiB, RS-035).
pub const MAX_XMP_BYTES: u64 = 8 * 1024 * 1024;

const MAX_XML_DEPTH: usize = 512;
const MAX_XMP_CONFLICT_RETRIES: usize = 3;

static XMP_LOCK_TABLE: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XMP_NS: &str = "http://ns.adobe.com/xap/1.0/";
const XMPDM_NS: &str = "http://ns.adobe.com/xmp/1.0/DynamicMedia/";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";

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
/// Uses `symlink_metadata` so dangling symlinks are still noticed and rejected downstream.
pub fn resolve_xmp_path(image_path: &Path) -> PathBuf {
    let standard = get_xmp_path(image_path);
    if fs::symlink_metadata(&standard).is_ok() {
        return standard;
    }
    let dt = get_darktable_xmp_path(image_path);
    if fs::symlink_metadata(&dt).is_ok() {
        return dt;
    }
    standard
}

/// Resolves all XMP sidecar target paths for `image_path` (RS-038).
///
/// - Returns both `<filename>.<ext>.xmp` and `<stem>.xmp` when both exist on disk.
/// - Returns the single existing path when only one exists.
/// - Defaults to `vec![<stem>.xmp]` when neither exists yet.
///
/// Uses `symlink_metadata` so symlinks (including dangling symlinks) are still surfaced
/// and rejected downstream by `ensure_safe_sidecar_path`.
pub fn resolve_xmp_paths(image_path: &Path) -> Vec<PathBuf> {
    let standard = get_xmp_path(image_path);
    let dt = get_darktable_xmp_path(image_path);
    let std_exists = fs::symlink_metadata(&standard).is_ok();
    let dt_exists = dt != standard && fs::symlink_metadata(&dt).is_ok();

    match (dt_exists, std_exists) {
        (true, true) => vec![dt, standard],
        (true, false) => vec![dt],
        (false, true) => vec![standard],
        (false, false) => vec![standard],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XmpFileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl XmpFileFingerprint {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        }
    }
}

#[derive(Debug, Clone)]
struct XmpSnapshot {
    bytes: Vec<u8>,
    fingerprint: XmpFileFingerprint,
}

fn read_open_file_snapshot(file: fs::File, path: &Path) -> Result<XmpSnapshot> {
    let meta = file
        .metadata()
        .with_context(|| format!("Failed to inspect XMP metadata {}", path.display()))?;
    if !meta.is_file() {
        bail!("XMP sidecar path is not a regular file: {}", path.display());
    }
    if meta.len() > MAX_XMP_BYTES {
        bail!(
            "XMP file {} exceeds maximum allowed size of {} bytes ({} bytes)",
            path.display(),
            MAX_XMP_BYTES,
            meta.len()
        );
    }

    let fingerprint = XmpFileFingerprint::from_metadata(&meta);
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(MAX_XMP_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("Failed to read XMP file {}", path.display()))?;
    if buf.len() as u64 > MAX_XMP_BYTES {
        bail!(
            "XMP file {} exceeds maximum allowed size of {} bytes",
            path.display(),
            MAX_XMP_BYTES
        );
    }

    Ok(XmpSnapshot {
        bytes: buf,
        fingerprint,
    })
}

fn read_xmp_bounded(path: &Path) -> Result<String> {
    let file = fs::File::open(path)
        .with_context(|| format!("Failed to open XMP file {}", path.display()))?;
    let snapshot = read_open_file_snapshot(file, path)?;
    String::from_utf8(snapshot.bytes)
        .with_context(|| format!("XMP file {} is not valid UTF-8", path.display()))
}

fn read_xmp_snapshot(path: &Path) -> Result<Option<XmpSnapshot>> {
    if !ensure_safe_sidecar_path(path, None)? {
        return Ok(None);
    }
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to open XMP file {}", path.display()));
        }
    };
    read_open_file_snapshot(file, path).map(Some)
}

fn snapshot_matches_disk(path: &Path, expected: Option<&XmpSnapshot>) -> Result<bool> {
    let current = read_xmp_snapshot(path)?;
    Ok(match (expected, current) {
        (None, None) => true,
        (Some(exp), Some(cur)) => exp.fingerprint == cur.fingerprint && exp.bytes == cur.bytes,
        _ => false,
    })
}

fn canonical_xmp_lock_key(path: &Path) -> PathBuf {
    let is_symlink = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    if !is_symlink && let Ok(canon) = crate::path_utils::canonicalize_clean(path) {
        return canon;
    }
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        let effective_parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = crate::path_utils::canonicalize_clean(effective_parent) {
            return crate::path_utils::strip_verbatim_prefix(canon_parent.join(file_name));
        }
    }
    crate::path_utils::strip_verbatim_prefix(path.to_path_buf())
}

fn acquire_xmp_lock_arcs(sorted_keys: &[PathBuf]) -> Vec<Arc<Mutex<()>>> {
    let table_mutex = XMP_LOCK_TABLE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut table = table_mutex.lock().unwrap_or_else(PoisonError::into_inner);
    if table.len() > 256 {
        table.retain(|_, weak| weak.strong_count() > 0);
    }
    sorted_keys
        .iter()
        .map(|key| {
            if let Some(existing) = table.get(key).and_then(Weak::upgrade) {
                return existing;
            }
            let arc = Arc::new(Mutex::new(()));
            table.insert(key.clone(), Arc::downgrade(&arc));
            arc
        })
        .collect()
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

// ============================================================================
// Lossless, namespace-aware XML tokenizer, DOM, and serializer (RS-031)
// ============================================================================

#[derive(Debug, Clone)]
struct XmlDocument {
    has_bom: bool,
    nodes: Vec<XmlNode>,
}

#[derive(Debug, Clone)]
enum XmlNode {
    Element(XmlElement),
    Text(String),
    Comment(String),
    ProcessingInstruction(String),
    CData(String),
    DocType(String),
}

#[derive(Debug, Clone)]
struct XmlAttr {
    leading_ws: String,
    name: String,
    ws_before_eq: String,
    ws_after_eq: String,
    quote: char,
    raw_value: String,
}

#[derive(Debug, Clone)]
struct XmlElement {
    name: String,
    attrs: Vec<XmlAttr>,
    open_trailing_ws: String,
    self_closing: bool,
    children: Vec<XmlNode>,
    close_trailing_ws: String,
}

impl XmlDocument {
    fn serialize(&self) -> String {
        let mut out = String::new();
        if self.has_bom {
            out.push('\u{FEFF}');
        }
        for node in &self.nodes {
            node.write_to(&mut out);
        }
        out
    }
}

impl XmlNode {
    fn write_to(&self, out: &mut String) {
        match self {
            XmlNode::Element(el) => el.write_to(out),
            XmlNode::Text(raw) => out.push_str(raw),
            XmlNode::Comment(body) => {
                out.push_str("<!--");
                out.push_str(body);
                out.push_str("-->");
            }
            XmlNode::ProcessingInstruction(raw) => {
                out.push_str("<?");
                out.push_str(raw);
                out.push_str("?>");
            }
            XmlNode::CData(body) => {
                out.push_str("<![CDATA[");
                out.push_str(body);
                out.push_str("]]>");
            }
            XmlNode::DocType(raw) => out.push_str(raw),
        }
    }
}

impl XmlElement {
    fn write_to(&self, out: &mut String) {
        out.push('<');
        out.push_str(&self.name);
        for attr in &self.attrs {
            out.push_str(&attr.leading_ws);
            out.push_str(&attr.name);
            out.push_str(&attr.ws_before_eq);
            out.push('=');
            out.push_str(&attr.ws_after_eq);
            out.push(attr.quote);
            out.push_str(&attr.raw_value);
            out.push(attr.quote);
        }
        out.push_str(&self.open_trailing_ws);
        if self.self_closing {
            out.push_str("/>");
        } else {
            out.push('>');
            for child in &self.children {
                child.write_to(out);
            }
            out.push_str("</");
            out.push_str(&self.name);
            out.push_str(&self.close_trailing_ws);
            out.push('>');
        }
    }
}

fn is_xml_ws(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn is_ncname_start_char(ch: char) -> bool {
    matches!(
        ch,
        'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{02FF}'
            | '\u{0370}'..='\u{037D}'
            | '\u{037F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

fn is_ncname_char(ch: char) -> bool {
    is_ncname_start_char(ch)
        || matches!(
            ch,
            '-' | '.' | '0'..='9' | '\u{00B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}'
        )
}

fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn escape_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_xml_attr(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

struct XmlParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> XmlParser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn starts_with(&self, s: &str) -> bool {
        self.rest().starts_with(s)
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn advance(&mut self, bytes: usize) {
        self.pos += bytes;
    }

    fn take_while_ws(&mut self) -> &'a str {
        let start = self.pos;
        for (rel_idx, ch) in self.rest().char_indices() {
            if !is_xml_ws(ch) {
                self.pos = start + rel_idx;
                return &self.src[start..self.pos];
            }
        }
        self.pos = self.src.len();
        &self.src[start..self.pos]
    }

    fn parse_qname(&mut self) -> Result<&'a str> {
        let start = self.pos;
        let mut seen_colon = false;
        let mut prev_was_colon = false;
        let mut count = 0usize;

        for (rel_idx, ch) in self.rest().char_indices() {
            if count == 0 {
                if !is_ncname_start_char(ch) {
                    bail!(
                        "Invalid XML name start character '{ch}' at byte {}",
                        self.pos
                    );
                }
            } else if ch == ':' {
                if seen_colon {
                    bail!("Multiple ':' in XML QName at byte {}", start + rel_idx);
                }
                seen_colon = true;
                prev_was_colon = true;
                count += 1;
                continue;
            } else if prev_was_colon {
                if !is_ncname_start_char(ch) {
                    bail!(
                        "Invalid XML local name start character '{ch}' at byte {}",
                        start + rel_idx
                    );
                }
                prev_was_colon = false;
            } else if !is_ncname_char(ch) {
                self.pos = start + rel_idx;
                return Ok(&self.src[start..self.pos]);
            }
            count += 1;
        }

        if count == 0 {
            bail!("Expected XML name at byte {}", self.pos);
        }
        if prev_was_colon {
            bail!("Trailing ':' in XML QName at byte {start}");
        }
        self.pos = self.src.len();
        Ok(&self.src[start..self.pos])
    }

    fn parse_comment(&mut self) -> Result<String> {
        let start = self.pos;
        self.advance(4); // "<!--"
        let Some(end) = self.rest().find("-->") else {
            bail!("Unclosed XML comment starting at byte {start}");
        };
        let body_slice = &self.rest()[..end];
        if body_slice.contains("--") || body_slice.ends_with('-') {
            bail!("Illegal '--' sequence inside XML comment starting at byte {start}");
        }
        let body = body_slice.to_string();
        self.advance(end + 3);
        Ok(body)
    }

    fn parse_pi(&mut self) -> Result<String> {
        let start = self.pos;
        self.advance(2); // "<?"
        let Some(end) = self.rest().find("?>") else {
            bail!("Unclosed XML processing instruction starting at byte {start}");
        };
        let body = &self.rest()[..end];
        let mut chars = body.chars();
        let Some(first) = chars.next() else {
            bail!("Empty XML processing instruction at byte {start}");
        };
        if !is_ncname_start_char(first) {
            bail!("Invalid XML processing instruction target at byte {start}");
        }
        for ch in chars {
            if is_xml_ws(ch) {
                break;
            }
            if !is_ncname_char(ch) {
                bail!("Invalid XML processing instruction target character '{ch}' at byte {start}");
            }
        }
        let raw = body.to_string();
        self.advance(end + 2);
        Ok(raw)
    }

    fn parse_cdata(&mut self) -> Result<String> {
        let start = self.pos;
        self.advance(9); // "<![CDATA["
        let Some(end) = self.rest().find("]]>") else {
            bail!("Unclosed CDATA section starting at byte {start}");
        };
        let body = self.rest()[..end].to_string();
        self.advance(end + 3);
        Ok(body)
    }

    fn parse_doctype(&mut self) -> Result<String> {
        let start = self.pos;
        self.advance("<!DOCTYPE".len());
        if !self.peek_char().is_some_and(is_xml_ws) {
            bail!("Malformed DOCTYPE declaration at byte {start}");
        }
        let mut bracket_depth: usize = 0;
        while !self.is_eof() {
            if self.starts_with("<!--") {
                let _ = self.parse_comment()?;
                continue;
            }
            if self.starts_with("<?") {
                self.advance(2);
                let Some(end) = self.rest().find("?>") else {
                    bail!("Unclosed processing instruction inside DOCTYPE at byte {start}");
                };
                self.advance(end + 2);
                continue;
            }
            let Some(ch) = self.peek_char() else {
                break;
            };
            match ch {
                '"' | '\'' => {
                    self.advance(1);
                    let Some(end) = self.rest().find(ch) else {
                        bail!("Unclosed string literal inside DOCTYPE at byte {start}");
                    };
                    self.advance(end + 1);
                }
                '[' => {
                    bracket_depth += 1;
                    self.advance(1);
                }
                ']' => {
                    if bracket_depth == 0 {
                        bail!("Unexpected ']' inside DOCTYPE at byte {}", self.pos);
                    }
                    bracket_depth -= 1;
                    self.advance(1);
                }
                '>' if bracket_depth == 0 => {
                    self.advance(1);
                    return Ok(self.src[start..self.pos].to_string());
                }
                _ => self.advance(ch.len_utf8()),
            }
        }
        bail!("Unclosed DOCTYPE declaration starting at byte {start}");
    }

    fn parse_start_tag(&mut self) -> Result<XmlElement> {
        let tag_start = self.pos;
        self.advance(1); // "<"
        let name = self.parse_qname()?.to_string();
        let mut attrs: Vec<XmlAttr> = Vec::new();

        loop {
            let ws = self.take_while_ws().to_string();
            if self.is_eof() {
                bail!("Unclosed start tag <{name}> starting at byte {tag_start}");
            }
            if self.starts_with("/>") {
                self.advance(2);
                return Ok(XmlElement {
                    name,
                    attrs,
                    open_trailing_ws: ws,
                    self_closing: true,
                    children: Vec::new(),
                    close_trailing_ws: String::new(),
                });
            }
            if self.starts_with(">") {
                self.advance(1);
                return Ok(XmlElement {
                    name,
                    attrs,
                    open_trailing_ws: ws,
                    self_closing: false,
                    children: Vec::new(),
                    close_trailing_ws: String::new(),
                });
            }

            if ws.is_empty() {
                bail!(
                    "Missing whitespace before attribute in <{name}> at byte {}",
                    self.pos
                );
            }

            let attr_name = self.parse_qname()?.to_string();
            if attrs.iter().any(|a| a.name == attr_name) {
                bail!("Duplicate attribute '{attr_name}' on <{name}>");
            }
            let ws_before_eq = self.take_while_ws().to_string();
            if !self.starts_with("=") {
                bail!(
                    "Expected '=' after attribute '{attr_name}' on <{name}> at byte {}",
                    self.pos
                );
            }
            self.advance(1);
            let ws_after_eq = self.take_while_ws().to_string();
            let quote = match self.peek_char() {
                Some('"') => '"',
                Some('\'') => '\'',
                _ => bail!(
                    "Expected quoted attribute value for '{attr_name}' on <{name}> at byte {}",
                    self.pos
                ),
            };
            self.advance(1);
            let val_start = self.pos;
            let Some(end_rel) = self.rest().find(quote) else {
                bail!(
                    "Unclosed attribute value for '{attr_name}' on <{name}> starting at byte {val_start}"
                );
            };
            let raw_slice = &self.rest()[..end_rel];
            if raw_slice.contains('<') {
                bail!("Unescaped '<' inside attribute '{attr_name}' on <{name}>");
            }
            let raw_value = raw_slice.to_string();
            self.advance(end_rel + 1);

            attrs.push(XmlAttr {
                leading_ws: ws,
                name: attr_name,
                ws_before_eq,
                ws_after_eq,
                quote,
                raw_value,
            });
        }
    }

    fn parse_end_tag(&mut self) -> Result<(String, String)> {
        let start = self.pos;
        self.advance(2); // "</"
        let name = self.parse_qname()?.to_string();
        let trailing_ws = self.take_while_ws().to_string();
        if !self.starts_with(">") {
            bail!("Malformed closing tag </{name}> starting at byte {start}");
        }
        self.advance(1);
        Ok((name, trailing_ws))
    }

    fn parse_document(mut self) -> Result<XmlDocument> {
        let has_bom = if self.starts_with("\u{FEFF}") {
            self.advance('\u{FEFF}'.len_utf8());
            true
        } else {
            false
        };

        let mut doc_nodes: Vec<XmlNode> = Vec::new();
        let mut stack: Vec<XmlElement> = Vec::new();
        let mut root_count: usize = 0;

        while !self.is_eof() {
            if self.starts_with("<!--") {
                let body = self.parse_comment()?;
                let node = XmlNode::Comment(body);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    doc_nodes.push(node);
                }
            } else if self.starts_with("<?") {
                let raw = self.parse_pi()?;
                let node = XmlNode::ProcessingInstruction(raw);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    doc_nodes.push(node);
                }
            } else if self.starts_with("<![CDATA[") {
                if stack.is_empty() {
                    bail!("CDATA section outside root element at byte {}", self.pos);
                }
                let body = self.parse_cdata()?;
                stack
                    .last_mut()
                    .unwrap()
                    .children
                    .push(XmlNode::CData(body));
            } else if self.starts_with("<!DOCTYPE") {
                if !stack.is_empty() || root_count > 0 {
                    bail!(
                        "DOCTYPE declaration is only allowed before the root element (byte {})",
                        self.pos
                    );
                }
                let raw = self.parse_doctype()?;
                doc_nodes.push(XmlNode::DocType(raw));
            } else if self.starts_with("<!") {
                bail!("Malformed XML declaration at byte {}", self.pos);
            } else if self.starts_with("</") {
                let (close_name, close_trailing_ws) = self.parse_end_tag()?;
                let Some(mut opened) = stack.pop() else {
                    bail!("Unexpected closing tag </{close_name}> with no matching start tag");
                };
                if opened.name != close_name {
                    bail!(
                        "Mismatched closing tag: expected </{}>, found </{close_name}>",
                        opened.name
                    );
                }
                opened.close_trailing_ws = close_trailing_ws;
                let node = XmlNode::Element(opened);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    doc_nodes.push(node);
                }
            } else if self.starts_with("<") {
                if stack.len() >= MAX_XML_DEPTH {
                    bail!("XML element nesting exceeds maximum depth of {MAX_XML_DEPTH}");
                }
                let el = self.parse_start_tag()?;
                if stack.is_empty() {
                    root_count += 1;
                    if root_count > 1 {
                        bail!("Multiple root elements in XML document (<{}>)", el.name);
                    }
                }
                if el.self_closing {
                    let node = XmlNode::Element(el);
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        doc_nodes.push(node);
                    }
                } else {
                    stack.push(el);
                }
            } else {
                let text_len = self.rest().find('<').unwrap_or(self.rest().len());
                let text = self.rest()[..text_len].to_string();
                if text.contains("]]>") {
                    bail!(
                        "Illegal ']]>' sequence in XML character data at byte {}",
                        self.pos
                    );
                }
                self.advance(text_len);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(XmlNode::Text(text));
                } else {
                    if !text.chars().all(is_xml_ws) {
                        bail!("Unexpected character data outside XML root element");
                    }
                    doc_nodes.push(XmlNode::Text(text));
                }
            }
        }

        if let Some(unclosed) = stack.pop() {
            bail!("Unclosed XML element <{}>", unclosed.name);
        }
        if root_count == 0 {
            bail!("XML document has no root element");
        }

        Ok(XmlDocument {
            has_bom,
            nodes: doc_nodes,
        })
    }
}

fn parse_xml(input: &str) -> Result<XmlDocument> {
    XmlParser::new(input).parse_document()
}

// ============================================================================
// Namespace scope & resolution
// ============================================================================

#[derive(Debug, Clone, Default)]
struct NsScope {
    frames: Vec<Vec<(Option<String>, String)>>,
}

impl NsScope {
    fn push_element(&mut self, el: &XmlElement) {
        let mut frame = Vec::new();
        for attr in &el.attrs {
            if attr.name == "xmlns" {
                frame.push((None, unescape_xml(&attr.raw_value)));
            } else if let Some(prefix) = attr.name.strip_prefix("xmlns:") {
                frame.push((Some(prefix.to_string()), unescape_xml(&attr.raw_value)));
            }
        }
        self.frames.push(frame);
    }

    fn pop(&mut self) {
        self.frames.pop();
    }

    fn bind_in_current_frame(&mut self, prefix: Option<String>, uri: String) {
        if let Some(frame) = self.frames.last_mut() {
            frame.push((prefix, uri));
        } else {
            self.frames.push(vec![(prefix, uri)]);
        }
    }

    fn has_prefix_decl(&self, prefix: &str) -> bool {
        if prefix == "xml" || prefix == "xmlns" {
            return true;
        }
        self.frames
            .iter()
            .rev()
            .any(|frame| frame.iter().any(|(k, _)| k.as_deref() == Some(prefix)))
    }

    fn lookup_prefix(&self, prefix: &str) -> Option<&str> {
        if prefix == "xml" {
            return Some(XML_NS);
        }
        if prefix == "xmlns" {
            return Some(XMLNS_NS);
        }
        for frame in self.frames.iter().rev() {
            for (k, uri) in frame.iter().rev() {
                if k.as_deref() == Some(prefix) {
                    return if uri.is_empty() {
                        None
                    } else {
                        Some(uri.as_str())
                    };
                }
            }
        }
        None
    }

    fn lookup_default_ns(&self) -> Option<&str> {
        for frame in self.frames.iter().rev() {
            for (k, uri) in frame.iter().rev() {
                if k.is_none() {
                    return if uri.is_empty() {
                        None
                    } else {
                        Some(uri.as_str())
                    };
                }
            }
        }
        None
    }

    /// Finds an active, non-shadowed prefixed binding for `target_uri` in scope.
    fn find_prefix_for_uri(&self, target_uri: &str) -> Option<String> {
        for frame in self.frames.iter().rev() {
            for (k, uri) in frame.iter().rev() {
                if let Some(prefix) = k
                    && uri == target_uri
                    && self.lookup_prefix(prefix) == Some(target_uri)
                {
                    return Some(prefix.clone());
                }
            }
        }
        None
    }
}

fn is_ns_decl_attr(name: &str) -> bool {
    name == "xmlns" || name.starts_with("xmlns:")
}

fn split_qname(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((prefix, local)) => (Some(prefix), local),
        None => (None, name),
    }
}

/// Fallback ONLY for standard XMP prefixes that are completely undeclared in scope
/// (preserves compatibility with legacy/minimal hand-authored XMP fixtures).
/// Explicitly declared bindings (including bindings to different URIs) always win.
fn unbound_xmp_prefix_fallback(prefix: &str) -> Option<&'static str> {
    match prefix {
        "xmp" => Some(XMP_NS),
        "xmpDM" => Some(XMPDM_NS),
        "dc" => Some(DC_NS),
        _ => None,
    }
}

fn resolve_element_ns_strict<'a>(
    el: &'a XmlElement,
    scope: &'a NsScope,
) -> (Option<&'a str>, &'a str) {
    match split_qname(&el.name) {
        (Some(prefix), local) => (scope.lookup_prefix(prefix), local),
        (None, local) => (scope.lookup_default_ns(), local),
    }
}

fn resolve_element_ns_with_fallback<'a>(
    el: &'a XmlElement,
    scope: &'a NsScope,
) -> (Option<&'a str>, &'a str) {
    match split_qname(&el.name) {
        (Some(prefix), local) => {
            if scope.has_prefix_decl(prefix) {
                (scope.lookup_prefix(prefix), local)
            } else {
                (unbound_xmp_prefix_fallback(prefix), local)
            }
        }
        (None, local) => (scope.lookup_default_ns(), local),
    }
}

fn resolve_attr_ns_strict<'a>(attr: &'a XmlAttr, scope: &'a NsScope) -> (Option<&'a str>, &'a str) {
    if is_ns_decl_attr(&attr.name) {
        return (None, &attr.name);
    }
    match split_qname(&attr.name) {
        (Some(prefix), local) => (scope.lookup_prefix(prefix), local),
        (None, local) => (None, local),
    }
}

fn resolve_attr_ns_with_fallback<'a>(
    attr: &'a XmlAttr,
    scope: &'a NsScope,
) -> (Option<&'a str>, &'a str) {
    if is_ns_decl_attr(&attr.name) {
        return (None, &attr.name);
    }
    match split_qname(&attr.name) {
        (Some(prefix), local) => {
            if scope.has_prefix_decl(prefix) {
                (scope.lookup_prefix(prefix), local)
            } else {
                (unbound_xmp_prefix_fallback(prefix), local)
            }
        }
        (None, local) => (None, local),
    }
}

// ============================================================================
// XMP DOM navigation & helpers
// ============================================================================

fn find_rdf_element(
    nodes: &[XmlNode],
    scope: &mut NsScope,
    path: &mut Vec<usize>,
) -> Option<NsScope> {
    for (idx, node) in nodes.iter().enumerate() {
        let XmlNode::Element(el) = node else {
            continue;
        };
        scope.push_element(el);
        path.push(idx);
        if resolve_element_ns_strict(el, scope) == (Some(RDF_NS), "RDF") {
            return Some(scope.clone());
        }
        if let Some(found) = find_rdf_element(&el.children, scope, path) {
            return Some(found);
        }
        path.pop();
        scope.pop();
    }
    None
}

fn get_element_by_path<'a>(nodes: &'a [XmlNode], path: &[usize]) -> Option<&'a XmlElement> {
    let (&first, rest) = path.split_first()?;
    let XmlNode::Element(el) = nodes.get(first)? else {
        return None;
    };
    let mut cur = el;
    for &idx in rest {
        let XmlNode::Element(next) = cur.children.get(idx)? else {
            return None;
        };
        cur = next;
    }
    Some(cur)
}

fn get_element_by_path_mut<'a>(
    nodes: &'a mut [XmlNode],
    path: &[usize],
) -> Option<&'a mut XmlElement> {
    let (&first, rest) = path.split_first()?;
    let XmlNode::Element(el) = nodes.get_mut(first)? else {
        return None;
    };
    let mut cur = el;
    for &idx in rest {
        let XmlNode::Element(next) = cur.children.get_mut(idx)? else {
            return None;
        };
        cur = next;
    }
    Some(cur)
}

fn is_owned_culling_prop(ns: Option<&str>, local: &str) -> bool {
    matches!(
        (ns, local),
        (Some(XMP_NS), "Rating")
            | (Some(XMP_NS), "Label")
            | (Some(XMPDM_NS), "pick")
            | (Some(XMPDM_NS), "good")
    )
}

fn is_owned_culling_attr(attr: &XmlAttr, scope: &NsScope) -> bool {
    if is_ns_decl_attr(&attr.name) {
        return false;
    }
    let (ns, local) = resolve_attr_ns_with_fallback(attr, scope);
    is_owned_culling_prop(ns, local)
}

fn is_owned_culling_element(el: &XmlElement, scope: &NsScope) -> bool {
    let (ns, local) = resolve_element_ns_with_fallback(el, scope);
    is_owned_culling_prop(ns, local)
}

#[derive(Debug, Clone, Copy)]
struct DescriptionCandidate {
    child_idx: usize,
    has_empty_about: bool,
    has_nonempty_about: bool,
    has_culling_fields: bool,
}

impl DescriptionCandidate {
    fn priority_rank(&self) -> u8 {
        match (
            self.has_empty_about,
            self.has_nonempty_about,
            self.has_culling_fields,
        ) {
            (true, false, true) => 0, // Primary rdf:about="" with existing culling fields
            (false, false, true) => 1, // Primary (absent about) with existing culling fields
            (true, false, false) => 2, // Primary rdf:about=""
            (false, false, false) => 3, // Primary (absent about)
            (_, true, true) => 4,     // Non-empty about, has existing culling fields
            _ => 5,                   // Fallback: first Description
        }
    }
}

fn is_rdf_container(resolved: (Option<&str>, &str)) -> bool {
    matches!(
        resolved,
        (Some(RDF_NS), "Bag") | (Some(RDF_NS), "Seq") | (Some(RDF_NS), "Alt")
    )
}

fn desc_has_dc_subject(desc: &XmlElement, desc_scope: &NsScope) -> bool {
    desc.children.iter().any(|node| {
        let XmlNode::Element(el) = node else {
            return false;
        };
        let mut el_scope = desc_scope.clone();
        el_scope.push_element(el);
        resolve_element_ns_with_fallback(el, &el_scope) == (Some(DC_NS), "subject")
    })
}

fn collect_description_candidates(
    rdf_el: &XmlElement,
    rdf_scope: &NsScope,
) -> Vec<DescriptionCandidate> {
    let mut out = Vec::new();
    for (idx, node) in rdf_el.children.iter().enumerate() {
        let XmlNode::Element(el) = node else {
            continue;
        };
        let mut desc_scope = rdf_scope.clone();
        desc_scope.push_element(el);
        if resolve_element_ns_strict(el, &desc_scope) != (Some(RDF_NS), "Description") {
            continue;
        }

        let mut has_empty_about = false;
        let mut has_nonempty_about = false;
        let mut has_culling_fields = false;

        for attr in &el.attrs {
            if is_ns_decl_attr(&attr.name) {
                continue;
            }
            if resolve_attr_ns_strict(attr, &desc_scope) == (Some(RDF_NS), "about")
                || attr.name == "about"
            {
                if unescape_xml(&attr.raw_value).is_empty() {
                    has_empty_about = true;
                } else {
                    has_nonempty_about = true;
                }
            }
            if is_owned_culling_attr(attr, &desc_scope) {
                has_culling_fields = true;
            }
        }

        if !has_culling_fields {
            for child in &el.children {
                let XmlNode::Element(child_el) = child else {
                    continue;
                };
                let mut child_scope = desc_scope.clone();
                child_scope.push_element(child_el);
                let resolved = resolve_element_ns_with_fallback(child_el, &child_scope);
                if is_owned_culling_prop(resolved.0, resolved.1)
                    || resolved == (Some(DC_NS), "subject")
                {
                    has_culling_fields = true;
                    break;
                }
            }
        }

        out.push(DescriptionCandidate {
            child_idx: idx,
            has_empty_about,
            has_nonempty_about,
            has_culling_fields,
        });
    }
    out
}

fn extract_simple_element_text(el: &XmlElement) -> Option<String> {
    let mut text = String::new();
    for child in &el.children {
        match child {
            XmlNode::Text(raw) => text.push_str(&unescape_xml(raw)),
            XmlNode::CData(body) => text.push_str(body),
            XmlNode::Comment(_) | XmlNode::ProcessingInstruction(_) => {}
            XmlNode::Element(_) | XmlNode::DocType(_) => return None,
        }
    }
    Some(text)
}

fn read_description_prop(
    desc: &XmlElement,
    desc_scope: &NsScope,
    target_ns: &str,
    target_local: &str,
) -> Option<String> {
    for attr in &desc.attrs {
        if is_ns_decl_attr(&attr.name) {
            continue;
        }
        if resolve_attr_ns_with_fallback(attr, desc_scope) == (Some(target_ns), target_local) {
            return Some(unescape_xml(&attr.raw_value));
        }
    }
    for child in &desc.children {
        let XmlNode::Element(child_el) = child else {
            continue;
        };
        let mut child_scope = desc_scope.clone();
        child_scope.push_element(child_el);
        if resolve_element_ns_with_fallback(child_el, &child_scope)
            == (Some(target_ns), target_local)
            && let Some(text) = extract_simple_element_text(child_el)
        {
            return Some(text);
        }
    }
    None
}

fn read_description_series_tags(desc: &XmlElement, desc_scope: &NsScope) -> Option<Vec<String>> {
    for child in &desc.children {
        let XmlNode::Element(subject_el) = child else {
            continue;
        };
        let mut subject_scope = desc_scope.clone();
        subject_scope.push_element(subject_el);
        if resolve_element_ns_with_fallback(subject_el, &subject_scope) != (Some(DC_NS), "subject")
        {
            continue;
        }

        let mut tags = Vec::new();
        for container_node in &subject_el.children {
            let XmlNode::Element(container_el) = container_node else {
                continue;
            };
            let mut container_scope = subject_scope.clone();
            container_scope.push_element(container_el);
            let resolved = resolve_element_ns_strict(container_el, &container_scope);
            if !is_rdf_container(resolved) {
                continue;
            }
            for item_node in &container_el.children {
                let XmlNode::Element(item_el) = item_node else {
                    continue;
                };
                let mut item_scope = container_scope.clone();
                item_scope.push_element(item_el);
                if resolve_element_ns_strict(item_el, &item_scope) != (Some(RDF_NS), "li") {
                    continue;
                }
                if let Some(text) = extract_simple_element_text(item_el) {
                    let trimmed = text.trim();
                    if parse_series_tag(trimmed).is_some() {
                        tags.push(trimmed.to_string());
                    }
                }
            }
        }
        return Some(tags);
    }
    None
}

// ============================================================================
// Public read / parse API
// ============================================================================

pub fn read_xmp_summary(image_path: &Path) -> Option<SidecarSummary> {
    let path = resolve_xmp_path(image_path);
    if !ensure_safe_sidecar_path(&path, None).ok()? {
        return None;
    }
    let content = read_xmp_bounded(&path).ok()?;
    parse_xmp_summary_strict(&content).ok()
}

pub fn parse_xmp_summary(content: &str) -> SidecarSummary {
    parse_xmp_summary_strict(content).unwrap_or_default()
}

fn parse_xmp_summary_strict(content: &str) -> Result<SidecarSummary> {
    let doc = parse_xml(content)?;
    let mut summary = SidecarSummary::default();

    let mut root_scope = NsScope::default();
    let mut rdf_path = Vec::new();
    let Some(rdf_scope) = find_rdf_element(&doc.nodes, &mut root_scope, &mut rdf_path) else {
        return Ok(summary);
    };
    let Some(rdf_el) = get_element_by_path(&doc.nodes, &rdf_path) else {
        return Ok(summary);
    };

    let candidates = collect_description_candidates(rdf_el, &rdf_scope);
    let Some(target) = candidates.iter().min_by_key(|c| c.priority_rank()).copied() else {
        return Ok(summary);
    };

    // Inspect target Description first, then any sibling primary-resource Descriptions
    // (skipping Descriptions that explicitly target a different rdf:about URI).
    let mut ordered_indices = vec![target.child_idx];
    for c in &candidates {
        if c.child_idx != target.child_idx && !c.has_nonempty_about {
            ordered_indices.push(c.child_idx);
        }
    }

    let mut rating_val: Option<i64> = None;
    let mut pick_val: Option<String> = None;
    let mut good_val: Option<String> = None;
    let mut label_val: Option<String> = None;
    let mut series_tags: Option<Vec<String>> = None;

    for idx in ordered_indices {
        let Some(XmlNode::Element(desc)) = rdf_el.children.get(idx) else {
            continue;
        };
        let mut desc_scope = rdf_scope.clone();
        desc_scope.push_element(desc);

        if rating_val.is_none()
            && let Some(raw) = read_description_prop(desc, &desc_scope, XMP_NS, "Rating")
            && let Ok(parsed) = raw.trim().parse::<i64>()
        {
            rating_val = Some(parsed);
        }
        if pick_val.is_none() {
            pick_val = read_description_prop(desc, &desc_scope, XMPDM_NS, "pick");
        }
        if good_val.is_none() {
            good_val = read_description_prop(desc, &desc_scope, XMPDM_NS, "good");
        }
        if label_val.is_none() {
            label_val = read_description_prop(desc, &desc_scope, XMP_NS, "Label");
        }
        if let Some(mut desc_tags) = read_description_series_tags(desc, &desc_scope) {
            series_tags
                .get_or_insert_with(Vec::new)
                .append(&mut desc_tags);
        }
    }

    if let Some(val) = rating_val {
        if val < 0 {
            summary.flag = Some(ImageFlag::Reject);
        } else {
            summary.rating = val.clamp(0, 5) as u8;
        }
    }

    if let Some(pick_str) = pick_val.as_deref().map(str::trim) {
        match pick_str {
            "1" => summary.flag = Some(ImageFlag::Pick),
            "-1" => summary.flag = Some(ImageFlag::Reject),
            _ => {}
        }
    } else if let Some(good_str) = good_val.as_deref().map(str::trim) {
        if good_str.eq_ignore_ascii_case("true") {
            summary.flag = Some(ImageFlag::Pick);
        } else if good_str.eq_ignore_ascii_case("false") {
            summary.flag = Some(ImageFlag::Reject);
        }
    }

    if let Some(lbl) = label_val {
        summary.color_label = xmp_label_to_color(&lbl);
    }

    if let Some(mut tags) = series_tags {
        tags.sort();
        tags.dedup();
        summary.series_tags = tags;
    }

    Ok(summary)
}

// ============================================================================
// XMP DOM mutation & fresh XMP generation
// ============================================================================

fn detect_attr_ws(el: &XmlElement) -> String {
    for attr in el.attrs.iter().rev() {
        if attr.leading_ws.contains('\n') {
            return attr.leading_ws.clone();
        }
    }
    if el.attrs.is_empty() {
        "\n   ".to_string()
    } else {
        " ".to_string()
    }
}

fn ensure_ns_prefix(
    target_el: &mut XmlElement,
    scope: &mut NsScope,
    uri: &str,
    preferred: &str,
    attr_ws: &str,
) -> String {
    if let Some(existing) = scope.find_prefix_for_uri(uri) {
        return existing;
    }
    let mut prefix = preferred.to_string();
    let mut suffix = 1u32;
    while scope.has_prefix_decl(&prefix) {
        prefix = format!("{preferred}{suffix}");
        suffix += 1;
    }
    target_el.attrs.push(XmlAttr {
        leading_ws: attr_ws.to_string(),
        name: format!("xmlns:{prefix}"),
        ws_before_eq: String::new(),
        ws_after_eq: String::new(),
        quote: '"',
        raw_value: escape_xml_attr(uri),
    });
    scope.bind_in_current_frame(Some(prefix.clone()), uri.to_string());
    prefix
}

fn remove_matching_elements<F>(children: &mut Vec<XmlNode>, mut should_remove: F) -> bool
where
    F: FnMut(&XmlElement) -> bool,
{
    let mut removed_any = false;
    let mut new_children: Vec<XmlNode> = Vec::with_capacity(children.len());
    for node in children.drain(..) {
        if let XmlNode::Element(ref el) = node
            && should_remove(el)
        {
            removed_any = true;
            if let Some(XmlNode::Text(prev)) = new_children.last_mut()
                && prev.chars().all(is_xml_ws)
                && let Some(nl_pos) = prev.rfind('\n')
            {
                let trim_pos = if nl_pos > 0 && prev.as_bytes()[nl_pos - 1] == b'\r' {
                    nl_pos - 1
                } else {
                    nl_pos
                };
                prev.truncate(trim_pos);
                if prev.is_empty() {
                    new_children.pop();
                }
            }
            continue;
        }
        new_children.push(node);
    }
    *children = new_children;
    removed_any
}

fn remove_child_at(children: &mut Vec<XmlNode>, target_idx: usize) {
    if target_idx >= children.len() {
        return;
    }
    children.remove(target_idx);
    if target_idx > 0
        && let Some(XmlNode::Text(prev)) = children.get_mut(target_idx - 1)
        && prev.chars().all(is_xml_ws)
        && let Some(nl_pos) = prev.rfind('\n')
    {
        let trim_pos = if nl_pos > 0 && prev.as_bytes()[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        prev.truncate(trim_pos);
        if prev.is_empty() {
            children.remove(target_idx - 1);
        }
    }
}

fn is_whitespace_only_nodes(nodes: &[XmlNode]) -> bool {
    nodes
        .iter()
        .all(|n| matches!(n, XmlNode::Text(t) if t.chars().all(is_xml_ws)))
}

fn is_empty_container_safe_to_remove(container_el: &XmlElement) -> bool {
    container_el.attrs.is_empty() && is_whitespace_only_nodes(&container_el.children)
}

fn is_empty_subject_safe_to_remove(subject_el: &XmlElement, container_idx: usize) -> bool {
    if !subject_el.attrs.is_empty() {
        return false;
    }
    for (idx, node) in subject_el.children.iter().enumerate() {
        if idx == container_idx {
            continue;
        }
        match node {
            XmlNode::Text(t) if t.chars().all(is_xml_ws) => {}
            _ => return false,
        }
    }
    true
}

fn detect_child_item_indent(parent: &XmlElement, fallback: &str) -> String {
    let mut has_newline = false;
    for (idx, node) in parent.children.iter().enumerate() {
        if let XmlNode::Text(t) = node
            && t.contains('\n')
        {
            has_newline = true;
            // Use the indentation immediately preceding an element child (not the closing tag ws)
            if idx + 1 < parent.children.len()
                && matches!(parent.children[idx + 1], XmlNode::Element(_))
                && let Some(nl) = t.rfind('\n')
            {
                return t[nl..].to_string();
            }
        }
    }
    if has_newline {
        fallback.to_string()
    } else {
        String::new()
    }
}

fn make_li_element(li_tag_name: &str, text: &str) -> XmlElement {
    XmlElement {
        name: li_tag_name.to_string(),
        attrs: Vec::new(),
        open_trailing_ws: String::new(),
        self_closing: false,
        children: vec![XmlNode::Text(escape_xml_text(text))],
        close_trailing_ws: String::new(),
    }
}

fn make_bag_element(rdf_prefix: &str, items: &[&str]) -> XmlElement {
    let bag_name = format!("{rdf_prefix}:Bag");
    let li_name = format!("{rdf_prefix}:li");
    let mut children = Vec::with_capacity(items.len() * 2 + 1);
    for item in items {
        children.push(XmlNode::Text("\n     ".to_string()));
        children.push(XmlNode::Element(make_li_element(&li_name, item)));
    }
    children.push(XmlNode::Text("\n    ".to_string()));
    XmlElement {
        name: bag_name,
        attrs: Vec::new(),
        open_trailing_ws: String::new(),
        self_closing: false,
        children,
        close_trailing_ws: String::new(),
    }
}

fn make_subject_element(dc_prefix: &str, rdf_prefix: &str, items: &[&str]) -> XmlElement {
    XmlElement {
        name: format!("{dc_prefix}:subject"),
        attrs: Vec::new(),
        open_trailing_ws: String::new(),
        self_closing: false,
        children: vec![
            XmlNode::Text("\n    ".to_string()),
            XmlNode::Element(make_bag_element(rdf_prefix, items)),
            XmlNode::Text("\n   ".to_string()),
        ],
        close_trailing_ws: String::new(),
    }
}

fn insert_child_before_closing_ws(
    parent: &mut XmlElement,
    leading_indent: &str,
    child: XmlElement,
    closing_indent: &str,
) {
    if parent.self_closing {
        parent.self_closing = false;
        parent.open_trailing_ws.clear();
        if !leading_indent.is_empty() {
            parent
                .children
                .push(XmlNode::Text(leading_indent.to_string()));
        }
        parent.children.push(XmlNode::Element(child));
        if !closing_indent.is_empty() {
            parent
                .children
                .push(XmlNode::Text(closing_indent.to_string()));
        }
        return;
    }

    let trailing_is_ws = matches!(
        parent.children.last(),
        Some(XmlNode::Text(t)) if t.chars().all(is_xml_ws)
    );
    let mut insert_pos = if trailing_is_ws {
        parent.children.len() - 1
    } else {
        parent.children.len()
    };

    if !leading_indent.is_empty() {
        parent
            .children
            .insert(insert_pos, XmlNode::Text(leading_indent.to_string()));
        insert_pos += 1;
    }
    parent.children.insert(insert_pos, XmlNode::Element(child));
    if !trailing_is_ws && !closing_indent.is_empty() {
        parent
            .children
            .push(XmlNode::Text(closing_indent.to_string()));
    }
}

/// Strips RapidSelect `series:<kind>:<id>` tags from all `<dc:subject>` elements in `desc`
/// (preserving arbitrary user keywords such as `series:my-trip` and updating existing `rdf:Bag`,
/// `rdf:Seq`, or `rdf:Alt` containers in place). If `new_series` is non-empty, writes them into
/// the first `<dc:subject>` (creating `<dc:subject><rdf:Bag>` if absent).
fn update_description_series_tags(
    desc: &mut XmlElement,
    desc_scope: &mut NsScope,
    attr_ws: &str,
    new_series: &[&str],
) {
    let subject_indices: Vec<usize> = desc
        .children
        .iter()
        .enumerate()
        .filter_map(|(idx, node)| {
            let XmlNode::Element(el) = node else {
                return None;
            };
            let mut el_scope = desc_scope.clone();
            el_scope.push_element(el);
            (resolve_element_ns_with_fallback(el, &el_scope) == (Some(DC_NS), "subject"))
                .then_some(idx)
        })
        .collect();

    if subject_indices.is_empty() {
        if !new_series.is_empty() {
            let dc_prefix = ensure_ns_prefix(desc, desc_scope, DC_NS, "dc", attr_ws);
            let rdf_prefix = ensure_ns_prefix(desc, desc_scope, RDF_NS, "rdf", attr_ws);
            let subj = make_subject_element(&dc_prefix, &rdf_prefix, new_series);
            insert_child_before_closing_ws(desc, "\n   ", subj, "\n  ");
        }
        return;
    }

    let mut subjects_to_remove: Vec<usize> = Vec::new();
    for (pos, &s_idx) in subject_indices.iter().enumerate() {
        let write_here = pos == 0 && !new_series.is_empty();
        let mut remove_empty_subject = false;

        if let XmlNode::Element(subject_el) = &mut desc.children[s_idx] {
            let mut subject_scope = desc_scope.clone();
            subject_scope.push_element(subject_el);

            let container_indices: Vec<usize> = subject_el
                .children
                .iter()
                .enumerate()
                .filter_map(|(idx, node)| {
                    let XmlNode::Element(el) = node else {
                        return None;
                    };
                    let mut el_scope = subject_scope.clone();
                    el_scope.push_element(el);
                    is_rdf_container(resolve_element_ns_strict(el, &el_scope)).then_some(idx)
                })
                .collect();

            if !container_indices.is_empty() {
                let primary_c_idx = container_indices[0];
                let mut primary_removed_any = false;
                let mut primary_now_empty = false;
                let mut extra_containers_to_remove: Vec<usize> = Vec::new();

                for (c_pos, &c_idx) in container_indices.iter().enumerate() {
                    if let XmlNode::Element(container_el) = &mut subject_el.children[c_idx] {
                        let mut container_scope = subject_scope.clone();
                        container_scope.push_element(container_el);

                        let item_indent = detect_child_item_indent(container_el, "\n     ");

                        let removed_any =
                            remove_matching_elements(&mut container_el.children, |el| {
                                let mut li_scope = container_scope.clone();
                                li_scope.push_element(el);
                                if resolve_element_ns_strict(el, &li_scope) != (Some(RDF_NS), "li")
                                {
                                    return false;
                                }
                                extract_simple_element_text(el)
                                    .is_some_and(|t| parse_series_tag(t.trim()).is_some())
                            });

                        if c_pos == 0 && write_here {
                            let li_tag_name = if let (Some(container_prefix), _) =
                                split_qname(&container_el.name)
                                && container_scope.lookup_prefix(container_prefix) == Some(RDF_NS)
                            {
                                format!("{container_prefix}:li")
                            } else if let Some(rdf_prefix) =
                                container_scope.find_prefix_for_uri(RDF_NS)
                            {
                                format!("{rdf_prefix}:li")
                            } else if container_scope.lookup_default_ns() == Some(RDF_NS) {
                                "li".to_string()
                            } else {
                                let p = ensure_ns_prefix(
                                    container_el,
                                    &mut container_scope,
                                    RDF_NS,
                                    "rdf",
                                    " ",
                                );
                                format!("{p}:li")
                            };

                            let closing_indent = if item_indent.is_empty() { "" } else { "\n    " };
                            for tag in new_series {
                                insert_child_before_closing_ws(
                                    container_el,
                                    &item_indent,
                                    make_li_element(&li_tag_name, tag),
                                    closing_indent,
                                );
                            }
                        } else if removed_any && is_empty_container_safe_to_remove(container_el) {
                            if c_pos == 0 {
                                primary_removed_any = true;
                                primary_now_empty = true;
                            } else {
                                extra_containers_to_remove.push(c_idx);
                            }
                        }
                    }
                }

                for c_idx in extra_containers_to_remove.into_iter().rev() {
                    remove_child_at(&mut subject_el.children, c_idx);
                }

                if primary_removed_any
                    && primary_now_empty
                    && is_empty_subject_safe_to_remove(subject_el, primary_c_idx)
                {
                    remove_empty_subject = true;
                }
            } else if write_here {
                let rdf_prefix =
                    ensure_ns_prefix(subject_el, &mut subject_scope, RDF_NS, "rdf", " ");
                let bag = make_bag_element(&rdf_prefix, new_series);
                insert_child_before_closing_ws(subject_el, "\n    ", bag, "\n   ");
            }
        }

        if remove_empty_subject {
            subjects_to_remove.push(s_idx);
        }
    }

    for s_idx in subjects_to_remove.into_iter().rev() {
        remove_child_at(&mut desc.children, s_idx);
    }
}

fn update_existing_xmp(existing: &str, summary: &SidecarSummary) -> Result<String> {
    let mut doc = parse_xml(existing)?;

    let mut root_scope = NsScope::default();
    let mut rdf_path = Vec::new();
    let Some(rdf_scope) = find_rdf_element(&doc.nodes, &mut root_scope, &mut rdf_path) else {
        bail!("Unrecognized XMP format: missing <rdf:RDF> element");
    };

    let (target_child_idx, primary_indices, series_target_idx) = {
        let rdf_el = get_element_by_path(&doc.nodes, &rdf_path)
            .ok_or_else(|| anyhow::anyhow!("Internal XML path error locating <rdf:RDF>"))?;
        let candidates = collect_description_candidates(rdf_el, &rdf_scope);
        let Some(target) = candidates.iter().min_by_key(|c| c.priority_rank()).copied() else {
            bail!("Unrecognized XMP format: missing <rdf:Description> element");
        };

        let mut primary: Vec<usize> = candidates
            .iter()
            .filter(|c| !c.has_nonempty_about)
            .map(|c| c.child_idx)
            .collect();
        if primary.is_empty() {
            primary.push(target.child_idx);
        }

        // Prefer writing series_tags into target_desc if it already has <dc:subject>,
        // otherwise into the first primary Description that already has <dc:subject>,
        // otherwise fall back to target_desc.
        let mut series_target = None;
        if let Some(XmlNode::Element(target_el)) = rdf_el.children.get(target.child_idx) {
            let mut scope = rdf_scope.clone();
            scope.push_element(target_el);
            if desc_has_dc_subject(target_el, &scope) {
                series_target = Some(target.child_idx);
            }
        }
        if series_target.is_none() {
            for &idx in &primary {
                if let Some(XmlNode::Element(el)) = rdf_el.children.get(idx) {
                    let mut scope = rdf_scope.clone();
                    scope.push_element(el);
                    if desc_has_dc_subject(el, &scope) {
                        series_target = Some(idx);
                        break;
                    }
                }
            }
        }

        (
            target.child_idx,
            primary,
            series_target.unwrap_or(target.child_idx),
        )
    };

    let mut new_series: Vec<&str> = Vec::new();
    for tag in &summary.series_tags {
        let trimmed = tag.trim();
        if !trimmed.is_empty() && !new_series.contains(&trimmed) {
            new_series.push(trimmed);
        }
    }

    let rdf_el = get_element_by_path_mut(&mut doc.nodes, &rdf_path)
        .ok_or_else(|| anyhow::anyhow!("Internal XML path error locating <rdf:RDF>"))?;

    // Preserve target_desc's existing attribute whitespace style before stripping culling attributes.
    let target_attr_ws = match rdf_el.children.get(target_child_idx) {
        Some(XmlNode::Element(el)) => detect_attr_ws(el),
        _ => bail!("Internal XML path error locating <rdf:Description>"),
    };

    // 1. Strip owned culling attributes, direct child elements, and RapidSelect series tags
    //    from ALL primary <rdf:Description> elements (keeping secondary rdf:about="..." untouched).
    //    Write updated series_tags into series_target_idx.
    for &idx in &primary_indices {
        let Some(XmlNode::Element(desc)) = rdf_el.children.get_mut(idx) else {
            continue;
        };
        let mut desc_scope = rdf_scope.clone();
        desc_scope.push_element(desc);
        let desc_attr_ws = if idx == target_child_idx {
            target_attr_ws.clone()
        } else {
            detect_attr_ws(desc)
        };

        desc.attrs
            .retain(|attr| !is_owned_culling_attr(attr, &desc_scope));
        remove_matching_elements(&mut desc.children, |child| {
            let mut child_scope = desc_scope.clone();
            child_scope.push_element(child);
            is_owned_culling_element(child, &child_scope)
        });

        let write_series = if idx == series_target_idx {
            new_series.as_slice()
        } else {
            &[]
        };
        update_description_series_tags(desc, &mut desc_scope, &desc_attr_ws, write_series);
    }

    // 2. Emit updated culling attributes into target_desc, declaring missing namespaces only when needed.
    let Some(XmlNode::Element(target_desc)) = rdf_el.children.get_mut(target_child_idx) else {
        bail!("Internal XML path error locating <rdf:Description>");
    };
    let mut desc_scope = rdf_scope;
    desc_scope.push_element(target_desc);

    let mut to_write: Vec<(&'static str, &'static str, &'static str, String)> = Vec::new();
    if summary.rating > 0 {
        to_write.push((XMP_NS, "xmp", "Rating", summary.rating.min(5).to_string()));
    } else if summary.flag == Some(ImageFlag::Reject) {
        to_write.push((XMP_NS, "xmp", "Rating", "-1".to_string()));
    }

    match summary.flag {
        Some(ImageFlag::Pick) => {
            to_write.push((XMPDM_NS, "xmpDM", "pick", "1".to_string()));
            to_write.push((XMPDM_NS, "xmpDM", "good", "true".to_string()));
        }
        Some(ImageFlag::Reject) => {
            to_write.push((XMPDM_NS, "xmpDM", "pick", "-1".to_string()));
            to_write.push((XMPDM_NS, "xmpDM", "good", "false".to_string()));
        }
        None => {}
    }

    if let Some(ref color) = summary.color_label
        && let Some(xmp_lbl) = color_to_xmp_label(color)
    {
        to_write.push((XMP_NS, "xmp", "Label", xmp_lbl.to_string()));
    }

    let mut resolved_attrs: Vec<(String, String)> = Vec::with_capacity(to_write.len());
    for (ns, default_prefix, local, value) in to_write {
        let prefix = ensure_ns_prefix(
            target_desc,
            &mut desc_scope,
            ns,
            default_prefix,
            &target_attr_ws,
        );
        resolved_attrs.push((format!("{prefix}:{local}"), value));
    }
    for (qname, value) in resolved_attrs {
        target_desc.attrs.push(XmlAttr {
            leading_ws: target_attr_ws.clone(),
            name: qname,
            ws_before_eq: String::new(),
            ws_after_eq: String::new(),
            quote: '"',
            raw_value: escape_xml_attr(&value),
        });
    }

    Ok(doc.serialize())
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
        let escaped = escape_xml_text(item);
        out.push_str(&format!("\n     <rdf:li>{escaped}</rdf:li>"));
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

struct PreparedXmpWrite {
    path: PathBuf,
    original: Option<XmpSnapshot>,
    updated_bytes: Option<Vec<u8>>,
}

fn rollback_xmp_writes(written: &[&PreparedXmpWrite]) {
    for entry in written.iter().rev() {
        if let Some(ref orig) = entry.original {
            if ensure_safe_sidecar_path(&entry.path, None).is_ok() {
                let _ = write_file_atomic(&entry.path, &orig.bytes);
            }
        } else if fs::symlink_metadata(&entry.path).is_ok_and(|m| m.file_type().is_file()) {
            let _ = fs::remove_file(&entry.path);
        }
    }
}

/// Synchronizes culling metadata (`flag`, `rating`, `color_label`, `series_tags`) to all
/// resolved XMP sidecar targets for `image_path` (updating both `<filename>.<ext>.xmp` and
/// `<stem>.xmp` when both exist, RS-038), preserving all existing third-party namespaces,
/// attributes, comments, sibling `<rdf:Description>` elements, and non-series `dc:subject` keywords.
///
/// Safety guarantee: All targets are validated and prepared before writing any target; if any
/// existing XMP file is malformed XML or does not contain a valid `<rdf:Description>`, or if an
/// external modification conflict persists, this returns an error and leaves all targets untouched.
pub fn sync_summary_to_xmp(image_path: &Path, summary: &SidecarSummary) -> Result<()> {
    sync_summary_to_specific_xmp_paths(image_path, &resolve_xmp_paths(image_path), summary)
}

/// Synchronizes culling metadata to an explicit list of XMP target paths for `image_path`.
/// Allows callers (such as RAW+JPG pair mutations) to deduplicate shared `<stem>.xmp` targets
/// while still updating per-file darktable XMPs consistently.
pub fn sync_summary_to_specific_xmp_paths(
    image_path: &Path,
    xmp_paths: &[PathBuf],
    summary: &SidecarSummary,
) -> Result<()> {
    sync_summary_to_specific_xmp_paths_impl(image_path, xmp_paths, summary, |_, _| Ok(()))
}

fn sync_summary_to_specific_xmp_paths_impl<F>(
    image_path: &Path,
    xmp_paths: &[PathBuf],
    summary: &SidecarSummary,
    mut before_write: F,
) -> Result<()>
where
    F: FnMut(&Path, usize) -> Result<()>,
{
    if !crate::path_utils::is_regular_non_symlink(image_path) {
        bail!(
            "Target image file does not exist or is not a regular file: {}",
            image_path.display()
        );
    }

    // Deduplicate and order targets by canonical key so concurrent callers locking
    // overlapping sets (e.g. [darktable, standard] vs [standard, darktable]) never deadlock.
    let mut target_map: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for xmp_path in xmp_paths {
        let key = canonical_xmp_lock_key(xmp_path);
        target_map.entry(key).or_insert_with(|| xmp_path.clone());
    }
    if target_map.is_empty() {
        return Ok(());
    }

    let sorted_keys: Vec<PathBuf> = target_map.keys().cloned().collect();
    let targets: Vec<PathBuf> = target_map.into_values().collect();
    let lock_arcs = acquire_xmp_lock_arcs(&sorted_keys);
    let _guards: Vec<MutexGuard<'_, ()>> = lock_arcs
        .iter()
        .map(|m| m.lock().unwrap_or_else(PoisonError::into_inner))
        .collect();

    let is_empty_cull = summary.flag.is_none()
        && summary.rating == 0
        && summary.color_label.is_none()
        && summary.series_tags.is_empty();

    for attempt in 0..MAX_XMP_CONFLICT_RETRIES {
        // Phase 1: Validate, read, and compute updated bytes for ALL targets before writing ANY.
        let mut prepared: Vec<PreparedXmpWrite> = Vec::with_capacity(targets.len());
        for path in &targets {
            let original = read_xmp_snapshot(path)?;
            let updated_bytes = match original {
                Some(ref snap) => {
                    let existing = std::str::from_utf8(&snap.bytes).with_context(|| {
                        format!("XMP file {} is not valid UTF-8", path.display())
                    })?;
                    let updated = update_existing_xmp(existing, summary).with_context(|| {
                        format!(
                            "Refusing to overwrite invalid or unrecognized XMP in {} to protect existing metadata",
                            path.display()
                        )
                    })?;
                    Some(updated.into_bytes())
                }
                None => {
                    if is_empty_cull {
                        None
                    } else {
                        Some(build_fresh_xmp(summary).into_bytes())
                    }
                }
            };
            prepared.push(PreparedXmpWrite {
                path: path.clone(),
                original,
                updated_bytes,
            });
        }

        // Phase 2: Conflict-checked atomic writes with rollback on conflict or write failure.
        let mut written: Vec<&PreparedXmpWrite> = Vec::with_capacity(prepared.len());
        let mut conflict_detected = false;

        for entry in &prepared {
            if let Err(e) = before_write(&entry.path, attempt) {
                rollback_xmp_writes(&written);
                return Err(e);
            }
            let unchanged = match snapshot_matches_disk(&entry.path, entry.original.as_ref()) {
                Ok(u) => u,
                Err(e) => {
                    rollback_xmp_writes(&written);
                    return Err(e);
                }
            };
            if !unchanged {
                rollback_xmp_writes(&written);
                conflict_detected = true;
                break;
            }
            if let Some(ref bytes) = entry.updated_bytes {
                if let Err(e) = write_file_atomic(&entry.path, bytes) {
                    rollback_xmp_writes(&written);
                    return Err(e);
                }
                written.push(entry);
            }
        }

        if !conflict_detected {
            return Ok(());
        }
    }

    bail!(
        "External modification conflict while updating XMP sidecar(s) for {} after {} attempts",
        image_path.display(),
        MAX_XMP_CONFLICT_RETRIES
    )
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
        fs::write(&img, b"fake raw").unwrap();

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
        fs::write(&img, b"fake raw").unwrap();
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
        fs::write(&img, b"fake raw").unwrap();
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
        fs::write(&img, b"fake raw").unwrap();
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

    #[cfg(unix)]
    #[test]
    fn xmp_read_and_write_reject_symlink_sidecar_and_missing_image() {
        let dir = temp_dir("symlink_xmp");
        let outside = temp_dir("symlink_xmp_outside");
        let secret = outside.join("secret.xmp");
        fs::write(
            &secret,
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmp:Rating="5"/></rdf:RDF></x:xmpmeta>"#,
        )
        .unwrap();

        let img = dir.join("DSC0010.ARW");
        fs::write(&img, b"raw").unwrap();
        let xmp_link = get_xmp_path(&img);
        std::os::unix::fs::symlink(&secret, &xmp_link).unwrap();

        // Reading symlinked XMP must fail closed (RS-008)
        assert!(read_xmp_summary(&img).is_none());

        // Writing symlinked XMP must fail and leave target secret untouched (RS-008)
        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 1,
            color_label: None,
            has_edits: false,
            series_tags: vec![],
        };
        assert!(sync_summary_to_xmp(&img, &summary).is_err());
        assert!(
            fs::read_to_string(&secret)
                .unwrap()
                .contains("Rating=\"5\"")
        );

        // Missing image file must also be rejected (RS-010/RS-013)
        let missing = dir.join("GONE.ARW");
        assert!(sync_summary_to_xmp(&missing, &summary).is_err());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn preserves_multiple_rdf_descriptions_and_only_updates_target() {
        let dir = temp_dir("multi_desc");
        let img = dir.join("DSC0100.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let second_desc = r#"  <rdf:Description rdf:about="urn:secondary:resource"
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmlns:dc="http://purl.org/dc/elements/1.1/"
   xmlns:custom="http://example.com/custom/"
   xmp:Rating="5"
   custom:note='do not touch'>
   <!-- second description comment -->
   <dc:subject>
    <rdf:Bag>
     <rdf:li>secondary-keyword</rdf:li>
     <rdf:li>series:hdr:20250101-000000-000-9999</rdf:li>
    </rdf:Bag>
   </dc:subject>
  </rdf:Description>"#;

        let multi = format!(
            r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
   crs:Exposure2012="+0.50"/>
{second_desc}
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#
        );
        fs::write(&xmp, &multi).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 3,
            color_label: Some("blue".to_string()),
            has_edits: false,
            series_tags: vec!["series:pano:20261201-101010-000-1234".to_string()],
        };
        sync_summary_to_xmp(&img, &summary).unwrap();

        let updated = fs::read_to_string(&xmp).unwrap();
        // Second Description must remain 100% byte-for-byte untouched
        assert!(
            updated.contains(second_desc),
            "second <rdf:Description> was modified:\n{updated}"
        );
        // Target Description must have its own xmlns:xmp declared (not fooled by sibling's xmlns:xmp)
        assert!(updated.contains(r#"crs:Exposure2012="+0.50""#));
        assert!(updated.contains(r#"xmp:Rating="3""#));
        assert!(updated.contains(r#"xmp:Label="Blue""#));
        assert!(updated.contains("<rdf:li>series:pano:20261201-101010-000-1234</rdf:li>"));

        // Reading back must reflect the primary target Description, not the secondary resource
        let parsed = read_xmp_summary(&img).expect("parsed multi-desc XMP");
        assert_eq!(parsed.rating, 3);
        assert_eq!(parsed.flag, Some(ImageFlag::Pick));
        assert_eq!(parsed.color_label.as_deref(), Some("blue"));
        assert_eq!(
            parsed.series_tags,
            vec!["series:pano:20261201-101010-000-1234".to_string()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_locally_declared_nonstandard_namespace_prefixes() {
        let dir = temp_dir("custom_ns_prefixes");
        let img = dir.join("DSC0200.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let custom_ns_xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <r1:RDF xmlns:r1="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <r1:Description r1:about=""
   xmlns:x1="http://ns.adobe.com/xap/1.0/"
   xmlns:dm1="http://ns.adobe.com/xmp/1.0/DynamicMedia/"
   xmlns:d1="http://purl.org/dc/elements/1.1/"
   x1:Rating="2"
   x1:Label="Yellow"
   dm1:pick="1"
   dm1:good="true">
   <d1:subject>
    <r1:Bag>
     <r1:li>street</r1:li>
     <r1:li>series:hdr:20260101-000000-000-0001</r1:li>
    </r1:Bag>
   </d1:subject>
  </r1:Description>
 </r1:RDF>
</x:xmpmeta>"#;
        fs::write(&xmp, custom_ns_xml).unwrap();

        let initial = read_xmp_summary(&img).expect("read custom-prefix XMP");
        assert_eq!(initial.rating, 2);
        assert_eq!(initial.flag, Some(ImageFlag::Pick));
        assert_eq!(initial.color_label.as_deref(), Some("yellow"));
        assert_eq!(
            initial.series_tags,
            vec!["series:hdr:20260101-000000-000-0001".to_string()]
        );

        let updated_summary = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 5,
            color_label: Some("green".to_string()),
            has_edits: false,
            series_tags: vec!["series:stack:20261215-080000-000-cafe".to_string()],
        };
        sync_summary_to_xmp(&img, &updated_summary).unwrap();

        let content = fs::read_to_string(&xmp).unwrap();
        // Existing bound prefixes must be reused without duplicating xmlns declarations
        assert!(
            !content.contains("xmlns:xmp="),
            "duplicated xmlns:xmp:\n{content}"
        );
        assert!(
            !content.contains("xmlns:xmpDM="),
            "duplicated xmlns:xmpDM:\n{content}"
        );
        assert!(
            !content.contains("xmlns:dc="),
            "duplicated xmlns:dc:\n{content}"
        );
        assert!(
            !content.contains("xmlns:rdf="),
            "duplicated xmlns:rdf:\n{content}"
        );

        assert!(
            content.contains(r#"x1:Rating="5""#),
            "expected x1:Rating:\n{content}"
        );
        assert!(
            content.contains(r#"x1:Label="Green""#),
            "expected x1:Label:\n{content}"
        );
        assert!(
            content.contains(r#"dm1:pick="-1""#),
            "expected dm1:pick:\n{content}"
        );
        assert!(
            content.contains(r#"dm1:good="false""#),
            "expected dm1:good:\n{content}"
        );
        assert!(
            content.contains("<r1:li>street</r1:li>"),
            "lost non-series li:\n{content}"
        );
        assert!(
            content.contains("<r1:li>series:stack:20261215-080000-000-cafe</r1:li>"),
            "missing new r1:li series tag:\n{content}"
        );
        assert!(!content.contains("series:hdr:20260101-000000-000-0001"));

        let roundtrip = read_xmp_summary(&img).expect("roundtrip custom-prefix XMP");
        assert_eq!(roundtrip.rating, 5);
        assert_eq!(roundtrip.flag, Some(ImageFlag::Reject));
        assert_eq!(roundtrip.color_label.as_deref(), Some("green"));
        assert_eq!(
            roundtrip.series_tags,
            vec!["series:stack:20261215-080000-000-cafe".to_string()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_xml_lang_comments_cdata_and_pi_in_dc_subject() {
        let dir = temp_dir("xml_lang_and_comments");
        let img = dir.join("DSC0300.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let rich_xmp = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<!-- top-level comment -->
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:dc="http://purl.org/dc/elements/1.1/"
   xmlns:custom="http://example.com/custom/">
   <custom:blob><![CDATA[raw <tag> & data]]></custom:blob>
   <dc:subject xml:lang="x-default" custom:keep="yes">
    <!-- subject leading comment -->
    <rdf:Bag>
     <!-- bag leading comment -->
     <rdf:li xml:lang="x-default">sunset &amp; sea</rdf:li>
     <rdf:li xml:lang="de">Sonnenuntergang</rdf:li>
     <rdf:li>series:hdr:20260101-000000-000-0001</rdf:li>
    </rdf:Bag>
    <!-- subject trailing comment -->
   </dc:subject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        fs::write(&xmp, rich_xmp).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: None,
            has_edits: false,
            series_tags: vec!["series:hdr:20261220-120000-000-beef".to_string()],
        };
        sync_summary_to_xmp(&img, &summary).unwrap();

        let content = fs::read_to_string(&xmp).unwrap();
        assert!(content.contains("<!-- top-level comment -->"));
        assert!(content.contains("<custom:blob><![CDATA[raw <tag> & data]]></custom:blob>"));
        assert!(content.contains(r#"<dc:subject xml:lang="x-default" custom:keep="yes">"#));
        assert!(content.contains("<!-- subject leading comment -->"));
        assert!(content.contains("<!-- bag leading comment -->"));
        assert!(content.contains("<!-- subject trailing comment -->"));
        assert!(content.contains(r#"<rdf:li xml:lang="x-default">sunset &amp; sea</rdf:li>"#));
        assert!(content.contains(r#"<rdf:li xml:lang="de">Sonnenuntergang</rdf:li>"#));
        assert!(content.contains("<rdf:li>series:hdr:20261220-120000-000-beef</rdf:li>"));
        assert!(!content.contains("series:hdr:20260101-000000-000-0001"));

        // Clearing series_tags must still preserve dc:subject attributes, comments, and non-series items
        let cleared = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: None,
            has_edits: false,
            series_tags: Vec::new(),
        };
        sync_summary_to_xmp(&img, &cleared).unwrap();
        let after_clear = fs::read_to_string(&xmp).unwrap();
        assert!(after_clear.contains(r#"<dc:subject xml:lang="x-default" custom:keep="yes">"#));
        assert!(after_clear.contains("<!-- bag leading comment -->"));
        assert!(after_clear.contains(r#"<rdf:li xml:lang="x-default">sunset &amp; sea</rdf:li>"#));
        assert!(!after_clear.contains("series:hdr:20261220-120000-000-beef"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_malformed_xml_without_modifying_original_file() {
        let dir = temp_dir("malformed_xml");
        let img = dir.join("DSC0400.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 5,
            color_label: Some("red".to_string()),
            has_edits: false,
            series_tags: vec!["series:hdr:20261220-000000-000-1111".to_string()],
        };

        let malformed_cases = [
            // Unclosed Description tag
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="">"#,
            // Mismatched closing tag
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=""></rdf:RDF></x:xmpmeta>"#,
            // Malformed unquoted attribute
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=unquoted/></rdf:RDF></x:xmpmeta>"#,
            // Missing whitespace between attributes
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=""xmp:Rating="1"/></rdf:RDF></x:xmpmeta>"#,
            // Unclosed XML comment
            r#"<!-- unclosed comment <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description/></rdf:RDF>"#,
            // Double hyphen disallowed inside XML 1.0 comments
            r#"<!-- bad -- comment --><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=""/></rdf:RDF></x:xmpmeta>"#,
            // Trailing hyphen before comment close (`--->`) disallowed by XML 1.0
            r#"<!-- bad ---><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about=""/></rdf:RDF></x:xmpmeta>"#,
        ];

        for bad in malformed_cases {
            fs::write(&xmp, bad).unwrap();
            assert!(
                sync_summary_to_xmp(&img, &summary).is_err(),
                "expected malformed XML to be rejected: {bad}"
            );
            assert_eq!(
                fs::read_to_string(&xmp).unwrap(),
                bad,
                "malformed XMP file must remain completely untouched"
            );
            assert!(
                read_xmp_summary(&img).is_none(),
                "read_xmp_summary should return None on malformed XML: {bad}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn syncs_both_standard_and_darktable_xmp_when_both_exist() {
        let dir = temp_dir("dual_xmp_targets");
        let img = dir.join("DSC0500.ARW");
        fs::write(&img, b"fake raw").unwrap();

        let std_xmp = get_xmp_path(&img);
        let dt_xmp = get_darktable_xmp_path(&img);

        fs::write(
            &std_xmp,
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:Exposure2012="+0.25"/></rdf:RDF></x:xmpmeta>"#,
        )
        .unwrap();
        fs::write(
            &dt_xmp,
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" darktable:xmp_version="5"/></rdf:RDF></x:xmpmeta>"#,
        )
        .unwrap();

        let resolved = resolve_xmp_paths(&img);
        assert_eq!(resolved, vec![dt_xmp.clone(), std_xmp.clone()]);

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: Some("purple".to_string()),
            has_edits: false,
            series_tags: vec!["series:hdr:20261221-090000-000-abcd".to_string()],
        };
        sync_summary_to_xmp(&img, &summary).unwrap();

        let std_content = fs::read_to_string(&std_xmp).unwrap();
        let dt_content = fs::read_to_string(&dt_xmp).unwrap();

        assert!(std_content.contains(r#"crs:Exposure2012="+0.25""#));
        assert!(std_content.contains(r#"xmp:Rating="4""#));
        assert!(std_content.contains(r#"xmp:Label="Purple""#));
        assert!(std_content.contains(r#"xmpDM:pick="1""#));
        assert!(std_content.contains("<rdf:li>series:hdr:20261221-090000-000-abcd</rdf:li>"));

        assert!(dt_content.contains(r#"darktable:xmp_version="5""#));
        assert!(dt_content.contains(r#"xmp:Rating="4""#));
        assert!(dt_content.contains(r#"xmp:Label="Purple""#));
        assert!(dt_content.contains(r#"xmpDM:pick="1""#));
        assert!(dt_content.contains("<rdf:li>series:hdr:20261221-090000-000-abcd</rdf:li>"));

        // Verify sync_summary_to_specific_xmp_paths updates only the requested subset
        let updated_dt_only = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 1,
            color_label: None,
            has_edits: false,
            series_tags: Vec::new(),
        };
        sync_summary_to_specific_xmp_paths(&img, std::slice::from_ref(&dt_xmp), &updated_dt_only)
            .unwrap();
        assert!(
            fs::read_to_string(&dt_xmp)
                .unwrap()
                .contains(r#"xmp:Rating="1""#)
        );
        assert!(
            fs::read_to_string(&std_xmp)
                .unwrap()
                .contains(r#"xmp:Rating="4""#)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_xmp_files_beyond_cap() {
        let dir = temp_dir("oversized_xmp");
        let img = dir.join("DSC0600.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let file = fs::File::create(&xmp).unwrap();
        file.set_len(MAX_XMP_BYTES + 1).unwrap();
        drop(file);

        assert!(read_xmp_bounded(&xmp).is_err());
        assert!(read_xmp_summary(&img).is_none());

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 5,
            color_label: None,
            has_edits: false,
            series_tags: Vec::new(),
        };
        assert!(sync_summary_to_xmp(&img, &summary).is_err());
        assert_eq!(fs::metadata(&xmp).unwrap().len(), MAX_XMP_BYTES + 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_xmpdm_good_and_replaces_element_form_properties() {
        let dir = temp_dir("element_form_and_good");
        let img = dir.join("DSC0700.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let elem_form = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmlns:xmpDM="http://ns.adobe.com/xmp/1.0/DynamicMedia/">
   <xmp:Rating>4</xmp:Rating>
   <xmp:Label>Purple</xmp:Label>
   <xmpDM:good>true</xmpDM:good>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
        fs::write(&xmp, elem_form).unwrap();

        let parsed = read_xmp_summary(&img).expect("parsed element-form XMP");
        assert_eq!(parsed.rating, 4);
        assert_eq!(parsed.color_label.as_deref(), Some("purple"));
        assert_eq!(parsed.flag, Some(ImageFlag::Pick));

        let updated = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 2,
            color_label: Some("red".to_string()),
            has_edits: false,
            series_tags: Vec::new(),
        };
        sync_summary_to_xmp(&img, &updated).unwrap();
        let after = fs::read_to_string(&xmp).unwrap();
        assert!(!after.contains("<xmp:Rating>"));
        assert!(!after.contains("<xmp:Label>"));
        assert!(!after.contains("<xmpDM:good>"));
        assert!(after.contains(r#"xmp:Rating="2""#));
        assert!(after.contains(r#"xmp:Label="Red""#));
        assert!(after.contains(r#"xmpDM:good="false""#));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn updates_and_clears_multiple_primary_descriptions_while_preserving_secondary() {
        let dir = temp_dir("multi_primary_desc");
        let img = dir.join("DSC0800.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let secondary_desc = r#"  <rdf:Description rdf:about="urn:secondary"
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmp:Rating="5"/>"#;

        let initial_xmp = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
   crs:Exposure2012="+0.50"
   xmp:Rating="4"/>
  <rdf:Description rdf:about=""
   xmlns:xmpDM="http://ns.adobe.com/xmp/1.0/DynamicMedia/"
   xmlns:dc="http://purl.org/dc/elements/1.1/"
   xmpDM:pick="1">
   <dc:subject>
    <rdf:Bag>
     <rdf:li>portrait</rdf:li>
     <rdf:li>series:hdr:20260101-000000-000-0001</rdf:li>
    </rdf:Bag>
   </dc:subject>
  </rdf:Description>
{secondary_desc}
 </rdf:RDF>
</x:xmpmeta>"#
        );
        fs::write(&xmp, &initial_xmp).unwrap();

        let initial = read_xmp_summary(&img).expect("parsed initial multi-primary XMP");
        assert_eq!(initial.rating, 4);
        assert_eq!(initial.flag, Some(ImageFlag::Pick));
        assert_eq!(
            initial.series_tags,
            vec!["series:hdr:20260101-000000-000-0001".to_string()]
        );

        // Update culling metadata across both primary blocks
        let updated = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 2,
            color_label: Some("green".to_string()),
            has_edits: false,
            series_tags: vec!["series:pano:20261221-100000-000-beef".to_string()],
        };
        sync_summary_to_xmp(&img, &updated).unwrap();

        let after_update = fs::read_to_string(&xmp).unwrap();
        assert!(
            after_update.contains(secondary_desc),
            "secondary Description was modified on update:\n{after_update}"
        );
        assert!(after_update.contains(r#"crs:Exposure2012="+0.50""#));
        assert!(after_update.contains(r#"xmp:Rating="2""#));
        assert!(after_update.contains(r#"xmp:Label="Green""#));
        assert!(after_update.contains(r#"xmpDM:pick="-1""#));
        assert!(!after_update.contains(r#"xmp:Rating="4""#));
        assert!(!after_update.contains(r#"xmpDM:pick="1""#));
        assert!(after_update.contains("<rdf:li>portrait</rdf:li>"));
        assert!(after_update.contains("<rdf:li>series:pano:20261221-100000-000-beef</rdf:li>"));
        assert!(!after_update.contains("series:hdr:20260101-000000-000-0001"));
        assert_eq!(
            after_update.matches("<dc:subject>").count(),
            1,
            "should update existing <dc:subject> without duplicating it:\n{after_update}"
        );

        let parsed_update = read_xmp_summary(&img).expect("parsed updated multi-primary XMP");
        assert_eq!(parsed_update.rating, 2);
        assert_eq!(parsed_update.flag, Some(ImageFlag::Reject));
        assert_eq!(parsed_update.color_label.as_deref(), Some("green"));
        assert_eq!(
            parsed_update.series_tags,
            vec!["series:pano:20261221-100000-000-beef".to_string()]
        );

        // Clear all culling metadata across both primary blocks
        let cleared = SidecarSummary::default();
        sync_summary_to_xmp(&img, &cleared).unwrap();

        let after_clear = fs::read_to_string(&xmp).unwrap();
        assert!(
            after_clear.contains(secondary_desc),
            "secondary Description was modified on clear:\n{after_clear}"
        );
        assert!(after_clear.contains(r#"crs:Exposure2012="+0.50""#));
        assert!(after_clear.contains("<rdf:li>portrait</rdf:li>"));
        assert!(!after_clear.contains(r#"xmp:Rating="2""#));
        assert!(!after_clear.contains(r#"xmp:Label="Green""#));
        assert!(!after_clear.contains("xmpDM:pick="));
        assert!(!after_clear.contains("xmpDM:good="));
        assert!(!after_clear.contains("series:pano:20261221-100000-000-beef"));

        let parsed_clear = read_xmp_summary(&img).expect("parsed cleared multi-primary XMP");
        assert_eq!(parsed_clear.rating, 0);
        assert_eq!(parsed_clear.flag, None);
        assert_eq!(parsed_clear.color_label, None);
        assert!(parsed_clear.series_tags.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_user_series_keywords_and_updates_rdf_seq_in_place() {
        let dir = temp_dir("user_series_and_seq");
        let img = dir.join("DSC0810.ARW");
        fs::write(&img, b"fake raw").unwrap();
        let xmp = get_xmp_path(&img);

        let seq_xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:dc="http://purl.org/dc/elements/1.1/">
   <dc:subject>
    <rdf:Seq>
     <rdf:li>series:my-trip</rdf:li>
     <rdf:li>series:autumn-2026</rdf:li>
     <rdf:li>series:hdr:20260101-000000-000-0001</rdf:li>
    </rdf:Seq>
   </dc:subject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
        fs::write(&xmp, seq_xmp).unwrap();

        // Update RapidSelect series tag: user `series:*` keywords must stay untouched,
        // and <rdf:Seq> must be updated in place with no duplicate <rdf:Bag>.
        let updated = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 3,
            color_label: None,
            has_edits: false,
            series_tags: vec!["series:stack:20261221-110000-000-cafe".to_string()],
        };
        sync_summary_to_xmp(&img, &updated).unwrap();

        let after_update = fs::read_to_string(&xmp).unwrap();
        assert!(
            after_update.contains("<rdf:li>series:my-trip</rdf:li>"),
            "user keyword series:my-trip was deleted:\n{after_update}"
        );
        assert!(
            after_update.contains("<rdf:li>series:autumn-2026</rdf:li>"),
            "user keyword series:autumn-2026 was deleted:\n{after_update}"
        );
        assert!(after_update.contains("<rdf:li>series:stack:20261221-110000-000-cafe</rdf:li>"));
        assert!(!after_update.contains("series:hdr:20260101-000000-000-0001"));
        assert!(after_update.contains("<rdf:Seq>"));
        assert!(
            !after_update.contains("<rdf:Bag"),
            "created duplicate <rdf:Bag> alongside <rdf:Seq>:\n{after_update}"
        );

        let parsed = read_xmp_summary(&img).expect("parsed Seq XMP");
        assert_eq!(
            parsed.series_tags,
            vec!["series:stack:20261221-110000-000-cafe".to_string()]
        );

        // Clearing RapidSelect series tags must still preserve user `series:*` keywords and <rdf:Seq>.
        let cleared = SidecarSummary::default();
        sync_summary_to_xmp(&img, &cleared).unwrap();
        let after_clear = fs::read_to_string(&xmp).unwrap();
        assert!(after_clear.contains("<rdf:li>series:my-trip</rdf:li>"));
        assert!(after_clear.contains("<rdf:li>series:autumn-2026</rdf:li>"));
        assert!(!after_clear.contains("series:stack:20261221-110000-000-cafe"));
        assert!(after_clear.contains("<rdf:Seq>"));
        assert!(!after_clear.contains("<rdf:Bag"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dual_xmp_sync_is_all_or_nothing_when_one_target_is_malformed() {
        let dir = temp_dir("dual_xmp_atomic");
        let img = dir.join("DSC0820.ARW");
        fs::write(&img, b"fake raw").unwrap();

        let dt_xmp = get_darktable_xmp_path(&img);
        let std_xmp = get_xmp_path(&img);

        let valid_dt = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" darktable:xmp_version="5" xmp:Rating="1"/></rdf:RDF></x:xmpmeta>"#;
        let malformed_std = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="">"#;

        fs::write(&dt_xmp, valid_dt).unwrap();
        fs::write(&std_xmp, malformed_std).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 5,
            color_label: Some("red".to_string()),
            has_edits: false,
            series_tags: vec!["series:hdr:20261221-120000-000-1234".to_string()],
        };

        assert!(sync_summary_to_xmp(&img, &summary).is_err());
        assert_eq!(
            fs::read_to_string(&dt_xmp).unwrap(),
            valid_dt,
            "valid darktable XMP must remain untouched when standard XMP is malformed"
        );
        assert_eq!(
            fs::read_to_string(&std_xmp).unwrap(),
            malformed_std,
            "malformed standard XMP must remain untouched"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retries_on_external_xmp_edit_and_rolls_back_on_persistent_conflict_or_write_error() {
        let dir = temp_dir("xmp_conflict_and_rollback");
        let img = dir.join("DSC0830.ARW");
        fs::write(&img, b"fake raw").unwrap();

        let dt_xmp = get_darktable_xmp_path(&img);
        let std_xmp = get_xmp_path(&img);

        let initial_dt = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" darktable:xmp_version="5"/></rdf:RDF></x:xmpmeta>"#;
        let initial_std = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:Exposure2012="+0.10"/></rdf:RDF></x:xmpmeta>"#;
        fs::write(&dt_xmp, initial_dt).unwrap();
        fs::write(&std_xmp, initial_std).unwrap();

        let summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: Some("blue".to_string()),
            has_edits: false,
            series_tags: Vec::new(),
        };

        // Case 1: One-time external edit on std_xmp between Phase 1 and Phase 2 -> retries and preserves external edit.
        let external_std = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:Exposure2012="+1.25"/></rdf:RDF></x:xmpmeta>"#;
        let targets = vec![dt_xmp.clone(), std_xmp.clone()];
        sync_summary_to_specific_xmp_paths_impl(&img, &targets, &summary, |path, attempt| {
            if attempt == 0 && path == std_xmp.as_path() {
                fs::write(&std_xmp, external_std)?;
            }
            Ok(())
        })
        .expect("should succeed on retry after single external modification");

        let std_after_retry = fs::read_to_string(&std_xmp).unwrap();
        assert!(
            std_after_retry.contains(r#"crs:Exposure2012="+1.25""#),
            "external edit was lost instead of merged on retry:\n{std_after_retry}"
        );
        assert!(std_after_retry.contains(r#"xmp:Rating="4""#));
        assert!(
            fs::read_to_string(&dt_xmp)
                .unwrap()
                .contains(r#"xmp:Rating="4""#)
        );

        // Case 2: Persistent external edits across all retry attempts -> returns conflict error and rolls back dt_xmp.
        fs::write(&dt_xmp, initial_dt).unwrap();
        fs::write(&std_xmp, initial_std).unwrap();
        let err = sync_summary_to_specific_xmp_paths_impl(
            &img,
            &targets,
            &summary,
            |path, attempt| {
                if path == std_xmp.as_path() {
                    let mutated = format!(
                        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:Exposure2012="+0.{attempt}9"/></rdf:RDF></x:xmpmeta>"#
                    );
                    fs::write(&std_xmp, mutated)?;
                }
                Ok(())
            },
        );
        assert!(err.is_err(), "persistent external conflict must fail");
        assert_eq!(
            fs::read_to_string(&dt_xmp).unwrap(),
            initial_dt,
            "dt_xmp must be rolled back to its original bytes on conflict failure"
        );

        // Case 3: Write error on second target after first target was written -> rolls back first target.
        fs::write(&dt_xmp, initial_dt).unwrap();
        fs::write(&std_xmp, initial_std).unwrap();
        let err = sync_summary_to_specific_xmp_paths_impl(&img, &targets, &summary, |path, _| {
            if path == std_xmp.as_path() {
                bail!("simulated write failure on second target");
            }
            Ok(())
        });
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&dt_xmp).unwrap(),
            initial_dt,
            "dt_xmp must be rolled back when second target write fails"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clamps_out_of_range_xmp_ratings_before_u8_cast() {
        let make_xmp = |rating: &str| {
            format!(
                r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
   xmlns:xmp="http://ns.adobe.com/xap/1.0/"
   xmp:Rating="{rating}"/>
 </rdf:RDF>
</x:xmpmeta>"#
            )
        };

        for raw in ["256", "258", "999999"] {
            let summary = parse_xmp_summary(&make_xmp(raw));
            assert_eq!(
                summary.rating, 5,
                "xmp:Rating=\"{raw}\" must clamp to 5 before converting to u8"
            );
            assert_eq!(summary.flag, None);
        }

        let rejected = parse_xmp_summary(&make_xmp("-1"));
        assert_eq!(rejected.flag, Some(ImageFlag::Reject));
        assert_eq!(rejected.rating, 0);

        let zero = parse_xmp_summary(&make_xmp("0"));
        assert_eq!(zero.flag, None);
        assert_eq!(zero.rating, 0);
    }
}
