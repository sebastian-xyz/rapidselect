use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, redirect};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::task::JoinSet;

use super::config::normalize_server_url;

/// Minimum Immich server version required for Asset Metadata API (matching RapidRAW).
pub const MIN_IMMICH_VERSION: (u32, u32, u32) = (2, 5, 0);
/// Exact metadata key used by CyberTimon/RapidRAW for `.rrdata` sidecar sync.
pub const RAPIDRAW_METADATA_KEY: &str = "rapidraw";

const PAGE_SIZE: u32 = 1000;
const PARALLEL_PAGES: usize = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const METADATA_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_REDIRECTS: usize = 5;
/// Hard safety cap for Immich thumbnail/preview responses (prevents OOM from misconfigured proxies).
pub const MAX_THUMBNAIL_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of bytes read from an HTTP error response body before constructing an error snippet.
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_ERROR_SNIPPET_CHARS: usize = 240;

/// Streams at most `max_bytes` from an HTTP error response so huge or infinite
/// error bodies can never trigger unbounded memory growth.
async fn read_bounded_error_snippet(mut response: Response, max_bytes: usize) -> String {
    let mut buf = Vec::with_capacity(max_bytes.min(1024));
    while buf.len() < max_bytes {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = max_bytes - buf.len();
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if buf.len() >= max_bytes {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    text.chars().take(MAX_ERROR_SNIPPET_CHARS).collect()
}

/// Validates an RFC 4122 UUID string (`8-4-4-4-12` hex) before interpolating into any URL.
pub fn is_valid_uuid(id: &str) -> bool {
    let b = id.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn require_uuid(id: &str, label: &str) -> Result<(), String> {
    if is_valid_uuid(id) {
        Ok(())
    } else {
        Err(format!("Invalid Immich {label} ID."))
    }
}

fn with_cause(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

pub fn detect_image_mime(content_type: Option<&str>, bytes: &[u8]) -> &'static str {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("image/webp") {
            return "image/webp";
        }
        if lower.contains("image/jpeg") || lower.contains("image/jpg") {
            return "image/jpeg";
        }
        if lower.contains("image/png") {
            return "image/png";
        }
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"\x89PNG" {
        return "image/png";
    }
    "image/jpeg"
}

/// Server-extracted EXIF fields returned by Immich's `ExifResponseDto`.
///
/// Note: Immich v2.5.0's `ExifResponseDto` omits `exposureMode` and `exposureBias`,
/// so these fields are `None` on standard Immich v2.5.0 servers; missing values must
/// never be assumed to indicate camera Auto Exposure Bracketing (AEB).
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ImmichExifInfo {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens_model: Option<String>,
    pub f_number: Option<f64>,
    pub exposure_time: Option<String>,
    pub iso: Option<u64>,
    pub focal_length: Option<f64>,
    pub exif_image_width: Option<u32>,
    pub exif_image_height: Option<u32>,
    pub file_size_in_byte: Option<u64>,
    pub date_time_original: Option<String>,
    pub orientation: Option<String>,
    #[serde(default)]
    pub exposure_bias: Option<f64>,
    #[serde(default)]
    pub exposure_mode: Option<serde_json::Value>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichAsset {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub original_file_name: String,
    #[serde(default)]
    pub original_path: Option<String>,
    #[serde(default)]
    pub file_modified_at: Option<String>,
    #[serde(default)]
    pub file_created_at: Option<String>,
    #[serde(default)]
    pub local_date_time: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub is_trashed: bool,
    #[serde(default)]
    pub owner_id: String,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub exif_info: Option<ImmichExifInfo>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichAlbum {
    pub id: String,
    pub album_name: String,
    #[serde(default)]
    pub asset_count: u64,
    #[serde(default)]
    pub album_thumbnail_asset_id: Option<String>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub shared: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichTimelineBucket {
    pub time_bucket: String,
    pub count: u64,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichStack {
    pub primary_asset_id: String,
    pub assets: Vec<ImmichAsset>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct ImmichUser {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichMetadataEntry {
    pub key: String,
    pub value: Value,
    #[serde(default)]
    pub updated_at: String,
    #[serde(skip)]
    pub etag: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BulkIdResponseItem {
    pub id: String,
    pub success: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumBulkResult {
    pub succeeded_ids: Vec<String>,
    pub failed: Vec<(String, String)>,
}

fn parse_album_bulk_result(
    requested_ids: &[String],
    items: Vec<BulkIdResponseItem>,
) -> AlbumBulkResult {
    let requested_set: HashSet<&str> = requested_ids.iter().map(String::as_str).collect();
    let mut seen_any: HashSet<String> = HashSet::with_capacity(requested_ids.len());
    let mut succeeded_seen: HashSet<String> = HashSet::with_capacity(requested_ids.len());
    let mut succeeded_order: Vec<String> = Vec::with_capacity(requested_ids.len());
    let mut failed_map: HashMap<String, String> = HashMap::new();
    let mut failed_order: Vec<String> = Vec::new();

    for item in items {
        // Strictly ignore unrequested IDs so a misbehaving server cannot cause local pruning of
        // unrelated assets.
        if !requested_set.contains(item.id.as_str()) {
            continue;
        }
        seen_any.insert(item.id.clone());
        if item.success {
            if succeeded_seen.insert(item.id.clone()) {
                succeeded_order.push(item.id);
            }
        } else {
            let reason = item
                .error
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| "rejected".to_string());
            let id_key = item.id.clone();
            failed_map.entry(id_key).or_insert_with(|| {
                failed_order.push(item.id);
                reason
            });
        }
    }

    // Fail-closed: if the server returned duplicate entries for the same ID where any entry failed,
    // treat that ID as failed and omit it from `succeeded_ids`.
    let succeeded_ids: Vec<String> = succeeded_order
        .into_iter()
        .filter(|id| !failed_map.contains_key(id))
        .collect();
    let mut failed: Vec<(String, String)> = failed_order
        .into_iter()
        .filter_map(|id| failed_map.remove(&id).map(|reason| (id, reason)))
        .collect();

    // Fail-closed: any requested asset ID omitted from the server's response is unconfirmed.
    for id in requested_ids {
        if seen_any.insert(id.clone()) {
            failed.push((id.clone(), "unconfirmed by server".to_string()));
        }
    }

    AlbumBulkResult {
        succeeded_ids,
        failed,
    }
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichConnectionInfo {
    pub version: String,
    pub user_id: String,
    pub user_name: String,
    pub user_email: String,
}

#[derive(Deserialize)]
struct ServerVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchPage {
    items: Vec<ImmichAsset>,
    next_page: Option<String>,
}

#[derive(Deserialize)]
struct SearchResponse {
    assets: SearchPage,
}

/// Strictly validates an HTTP 3xx redirect target to prevent `x-api-key` leakage across hosts,
/// unexpected ports, non-HTTP(S) schemes, or `https -> http` transport downgrades (RS-081).
fn is_redirect_target_allowed(
    allowed_host: &str,
    allowed_port: Option<u16>,
    base_is_https: bool,
    previous: &[Url],
    target: &Url,
) -> bool {
    if !matches!(target.scheme(), "http" | "https") {
        return false;
    }
    let same_host = target
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case(allowed_host));
    let any_https = base_is_https || previous.iter().any(|u| u.scheme() == "https");
    let downgrade = any_https && target.scheme() != "https";
    let same_port_or_https_upgrade = target.port_or_known_default() == allowed_port
        || (!any_https
            && target.scheme() == "https"
            && target.port_or_known_default() == Some(443));

    same_host && !downgrade && same_port_or_https_upgrade
}

#[derive(Clone)]
pub struct ImmichClient {
    base: String,
    api_key: String,
    http: Client,
}

impl ImmichClient {
    pub fn new(server_url: &str, api_key: &str, allow_invalid_certs: bool) -> Result<Self, String> {
        let base = normalize_server_url(server_url)?;
        let key = api_key.trim();
        if key.is_empty() {
            return Err("Please enter an Immich API key.".to_string());
        }

        // Prevent `x-api-key` from ever leaking across hosts, ports, or scheme downgrades on
        // HTTP 3xx redirects (RS-081).
        let parsed_base =
            Url::parse(&base).map_err(|e| format!("Invalid Immich server URL: {e}"))?;
        let allowed_host = parsed_base
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let allowed_port = parsed_base.port_or_known_default();
        let base_is_https = parsed_base.scheme() == "https";

        let redirect_policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("Too many HTTP redirects from Immich server.");
            }
            if !is_redirect_target_allowed(
                &allowed_host,
                allowed_port,
                base_is_https,
                attempt.previous(),
                attempt.url(),
            ) {
                return attempt.error(
                    "Redirect to a different host or insecure protocol blocked (API key protection).",
                );
            }
            attempt.follow()
        });

        // SECURITY (RS-081): `danger_accept_invalid_certs(true)` disables ALL TLS certificate AND
        // hostname verification for this Immich client (vulnerable to active MITM attacks). It is
        // strictly opt-in via the user's explicit setting (`immich_allow_invalid_certs`), defaults
        // to `false`, and is accompanied by an explicit security warning in Settings.
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .redirect(redirect_policy)
            .danger_accept_invalid_certs(allow_invalid_certs)
            .build()
            .map_err(|e| format!("Failed to create HTTP client: {e}"))?;

        Ok(Self {
            base,
            api_key: key.to_string(),
            http,
        })
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}/api{}", self.base, path))
            .header("x-api-key", &self.api_key)
            .header("Accept", "application/json")
    }

    async fn send(&self, builder: RequestBuilder, what: &str) -> Result<Response, String> {
        let response = builder
            .send()
            .await
            .map_err(|e| format!("Immich unreachable ({what}): {}", with_cause(&e)))?;
        Self::accepted(response, what).await
    }

    async fn accepted(response: Response, what: &str) -> Result<Response, String> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let snippet = read_bounded_error_snippet(response, MAX_ERROR_BODY_BYTES).await;
        Err(format!(
            "Immich rejected request ({what}, HTTP {}): {snippet}",
            status.as_u16()
        ))
    }

    async fn json<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        what: &str,
    ) -> Result<T, String> {
        self.send(builder, what)
            .await?
            .json::<T>()
            .await
            .map_err(|e| format!("Unexpected response from Immich ({what}): {e}"))
    }

    pub async fn version_numbers(&self) -> Result<(u32, u32, u32), String> {
        let v: ServerVersion = self
            .json(
                self.request(Method::GET, "/server/version"),
                "server version",
            )
            .await?;
        Ok((v.major, v.minor, v.patch))
    }

    pub async fn me(&self) -> Result<ImmichUser, String> {
        self.json(self.request(Method::GET, "/users/me"), "current user")
            .await
    }

    pub async fn verify_connection(&self) -> Result<ImmichConnectionInfo, String> {
        let version = self.version_numbers().await?;
        let version_str = format!("{}.{}.{}", version.0, version.1, version.2);
        if version < MIN_IMMICH_VERSION {
            return Err(format!(
                "Immich {version_str} is too old. RapidRAW metadata sync requires Immich {}.{}.{} or newer.",
                MIN_IMMICH_VERSION.0, MIN_IMMICH_VERSION.1, MIN_IMMICH_VERSION.2
            ));
        }
        let user = self.me().await?;
        Ok(ImmichConnectionInfo {
            version: version_str,
            user_id: user.id,
            user_name: user.name,
            user_email: user.email,
        })
    }

    pub async fn albums(&self) -> Result<Vec<ImmichAlbum>, String> {
        let albums: Vec<ImmichAlbum> = self
            .json(self.request(Method::GET, "/albums"), "albums")
            .await?;
        Ok(albums
            .into_iter()
            .filter(|a| is_valid_uuid(&a.id))
            .collect())
    }

    pub async fn create_album(&self, name: &str) -> Result<ImmichAlbum, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("Album name must not be empty.".to_string());
        }
        self.json(
            self.request(Method::POST, "/albums")
                .json(&json!({ "albumName": trimmed })),
            "create album",
        )
        .await
    }

    pub async fn add_to_album(
        &self,
        album_id: &str,
        asset_ids: &[String],
    ) -> Result<AlbumBulkResult, String> {
        require_uuid(album_id, "album")?;
        for id in asset_ids {
            require_uuid(id, "asset")?;
        }
        if asset_ids.is_empty() {
            return Ok(AlbumBulkResult::default());
        }
        let items: Vec<BulkIdResponseItem> = self
            .json(
                self.request(Method::PUT, &format!("/albums/{album_id}/assets"))
                    .json(&json!({ "ids": asset_ids })),
                "add to album",
            )
            .await?;
        Ok(parse_album_bulk_result(asset_ids, items))
    }

    pub async fn remove_from_album(
        &self,
        album_id: &str,
        asset_ids: &[String],
    ) -> Result<AlbumBulkResult, String> {
        require_uuid(album_id, "album")?;
        for id in asset_ids {
            require_uuid(id, "asset")?;
        }
        if asset_ids.is_empty() {
            return Ok(AlbumBulkResult::default());
        }
        let items: Vec<BulkIdResponseItem> = self
            .json(
                self.request(Method::DELETE, &format!("/albums/{album_id}/assets"))
                    .json(&json!({ "ids": asset_ids })),
                "remove from album",
            )
            .await?;
        Ok(parse_album_bulk_result(asset_ids, items))
    }

    pub async fn timeline_buckets(&self) -> Result<Vec<ImmichTimelineBucket>, String> {
        self.json(
            self.request(Method::GET, "/timeline/buckets?visibility=timeline"),
            "Timeline",
        )
        .await
    }

    pub async fn stacks(&self) -> Result<Vec<ImmichStack>, String> {
        let stacks: Vec<ImmichStack> = self
            .json(self.request(Method::GET, "/stacks"), "Stacks")
            .await?;
        Ok(stacks
            .into_iter()
            .filter(|s| {
                is_valid_uuid(&s.primary_asset_id) && s.assets.iter().all(|a| is_valid_uuid(&a.id))
            })
            .collect())
    }

    pub async fn search_metadata(&self, query: Value) -> Result<Vec<ImmichAsset>, String> {
        let (mut found, mut has_more) = self.search_page(&query, 1).await?;
        let mut next_page = 2u32;

        while has_more {
            let mut set = JoinSet::new();
            for offset in 0..PARALLEL_PAGES {
                let page = next_page + offset as u32;
                let client = self.clone();
                let q = query.clone();
                set.spawn(async move { (page, client.search_page(&q, page).await) });
            }

            let mut results: Vec<(u32, (Vec<ImmichAsset>, bool))> =
                Vec::with_capacity(PARALLEL_PAGES);
            while let Some(joined) = set.join_next().await {
                let (page, res) = joined.map_err(|e| format!("Search aborted: {e}"))?;
                results.push((page, res?));
            }
            results.sort_by_key(|(page, _)| *page);

            has_more = false;
            for (_page, (items, page_has_next)) in results {
                found.extend(items);
                has_more = page_has_next;
                if !page_has_next {
                    break;
                }
            }
            next_page += PARALLEL_PAGES as u32;
        }

        found.retain(|a| is_valid_uuid(&a.id));
        Ok(found)
    }

    async fn search_page(
        &self,
        query: &Value,
        page: u32,
    ) -> Result<(Vec<ImmichAsset>, bool), String> {
        let mut body = query.clone();
        body["page"] = json!(page);
        body["size"] = json!(PAGE_SIZE);
        let result: SearchResponse = self
            .json(
                self.request(Method::POST, "/search/metadata").json(&body),
                "search",
            )
            .await?;
        Ok((result.assets.items, result.assets.next_page.is_some()))
    }

    pub async fn asset(&self, asset_id: &str) -> Result<ImmichAsset, String> {
        require_uuid(asset_id, "asset")?;
        self.json(
            self.request(Method::GET, &format!("/assets/{asset_id}")),
            "asset",
        )
        .await
    }

    pub async fn get_metadata(
        &self,
        asset_id: &str,
        key: &str,
    ) -> Result<Option<ImmichMetadataEntry>, String> {
        require_uuid(asset_id, "asset")?;
        let response = self
            .request(Method::GET, &format!("/assets/{asset_id}/metadata/{key}"))
            .timeout(METADATA_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("Immich unreachable (metadata): {}", with_cause(&e)))?;

        let status = response.status();
        if status.is_success() {
            let etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let mut entry = response
                .json::<ImmichMetadataEntry>()
                .await
                .map_err(|e| format!("Unexpected metadata response from Immich: {e}"))?;
            entry.etag = etag;
            return Ok(Some(entry));
        }

        let detail = read_bounded_error_snippet(response, MAX_ERROR_BODY_BYTES).await;
        if status == StatusCode::NOT_FOUND
            || (status == StatusCode::BAD_REQUEST
                && detail.to_ascii_lowercase().contains("not found"))
        {
            return Ok(None);
        }

        Err(if detail.trim().is_empty() {
            format!("Immich rejected metadata read (HTTP {})", status.as_u16())
        } else {
            format!(
                "Immich rejected metadata read (HTTP {}): {detail}",
                status.as_u16()
            )
        })
    }

    pub async fn set_metadata(
        &self,
        asset_id: &str,
        key: &str,
        value: &Value,
    ) -> Result<String, String> {
        self.set_metadata_conditional(asset_id, key, value, None)
            .await
    }

    pub async fn set_metadata_conditional(
        &self,
        asset_id: &str,
        key: &str,
        value: &Value,
        if_match: Option<&str>,
    ) -> Result<String, String> {
        require_uuid(asset_id, "asset")?;
        let mut builder = self
            .request(Method::PUT, &format!("/assets/{asset_id}/metadata"))
            .timeout(METADATA_TIMEOUT)
            .json(&json!({ "items": [{ "key": key, "value": value }] }));
        // Only send `If-Match` for strong ETags (RFC 7232 §3.1) so strict reverse proxies do not
        // reject weak Express/NestJS ETags (`W/"..."`) with spurious HTTP 412 responses.
        if let Some(etag) = if_match
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("W/") && !s.starts_with("w/"))
        {
            builder = builder.header(reqwest::header::IF_MATCH, etag);
        }

        let response = builder
            .send()
            .await
            .map_err(|e| format!("Immich unreachable (save metadata): {}", with_cause(&e)))?;
        let status = response.status();
        if status == StatusCode::CONFLICT || status == StatusCode::PRECONDITION_FAILED {
            let detail = read_bounded_error_snippet(response, MAX_ERROR_BODY_BYTES).await;
            let snippet: String = detail.chars().take(160).collect();
            return Err(if snippet.trim().is_empty() {
                format!(
                    "Conflict: remote RapidRAW metadata for {asset_id} changed concurrently (HTTP {}).",
                    status.as_u16()
                )
            } else {
                format!(
                    "Conflict: remote RapidRAW metadata for {asset_id} changed concurrently (HTTP {}): {snippet}",
                    status.as_u16()
                )
            });
        }

        let response = Self::accepted(response, "save metadata").await?;
        let entries: Vec<ImmichMetadataEntry> = response
            .json()
            .await
            .map_err(|e| format!("Unexpected response from Immich (save metadata): {e}"))?;

        entries
            .into_iter()
            .find(|e| e.key == key)
            .map(|e| e.updated_at)
            .ok_or_else(|| "Immich did not confirm the saved metadata.".to_string())
    }

    pub async fn trash_assets(&self, asset_ids: &[String]) -> Result<(), String> {
        for id in asset_ids {
            require_uuid(id, "asset")?;
        }
        if asset_ids.is_empty() {
            return Ok(());
        }
        self.send(
            self.request(Method::DELETE, "/assets")
                .json(&json!({ "ids": asset_ids, "force": false })),
            "move to Immich Trash",
        )
        .await
        .map(|_| ())
    }

    pub async fn fetch_thumbnail(
        &self,
        asset_id: &str,
        size: &str,
    ) -> Result<(Vec<u8>, &'static str), String> {
        require_uuid(asset_id, "asset")?;
        let size_param = match size {
            "thumbnail" => "thumbnail",
            _ => "preview",
        };
        let mut response = self
            .send(
                self.http
                    .request(
                        Method::GET,
                        format!(
                            "{}/api/assets/{asset_id}/thumbnail?size={size_param}",
                            self.base
                        ),
                    )
                    .header("x-api-key", &self.api_key)
                    .header("Accept", "image/*"),
                "thumbnail",
            )
            .await?;

        if let Some(len) = response.content_length()
            && len > MAX_THUMBNAIL_BYTES as u64
        {
            return Err(format!(
                "Immich preview image exceeds safety limit ({} MB).",
                MAX_THUMBNAIL_BYTES / (1024 * 1024)
            ));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let initial_cap = response
            .content_length()
            .map(|n| (n as usize).min(MAX_THUMBNAIL_BYTES))
            .unwrap_or(64 * 1024);
        let mut bytes = Vec::with_capacity(initial_cap);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("Failed to download Immich preview image: {e}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_THUMBNAIL_BYTES {
                return Err(format!(
                    "Immich preview image exceeds safety limit ({} MB).",
                    MAX_THUMBNAIL_BYTES / (1024 * 1024)
                ));
            }
            bytes.extend_from_slice(&chunk);
        }

        let mime = detect_image_mime(content_type.as_deref(), &bytes);
        Ok((bytes, mime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_rfc4122_uuids_strictly() {
        assert!(is_valid_uuid("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_uuid("ABCDEF01-2345-6789-abcd-ef0123456789"));
        assert!(!is_valid_uuid(""));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716-44665544000"));
        assert!(!is_valid_uuid("../etc/passwd"));
        assert!(!is_valid_uuid(
            "550e8400-e29b-41d4-a716-446655440000/original"
        ));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716-44665544000g"));
    }

    #[test]
    fn detects_image_mime_from_header_and_magic_bytes() {
        assert_eq!(
            detect_image_mime(Some("image/webp; charset=binary"), &[]),
            "image/webp"
        );
        assert_eq!(detect_image_mime(Some("image/jpeg"), &[]), "image/jpeg");
        assert_eq!(
            detect_image_mime(None, b"RIFF\x00\x00\x00\x00WEBP"),
            "image/webp"
        );
        assert_eq!(detect_image_mime(None, b"\x89PNG\r\n\x1a\n"), "image/png");
        assert_eq!(detect_image_mime(None, b"\xff\xd8\xff\xe0"), "image/jpeg");
    }

    #[test]
    fn min_version_check_matches_rapidraw() {
        assert!((2, 4, 9) < MIN_IMMICH_VERSION);
        assert!((2, 5, 0) >= MIN_IMMICH_VERSION);
        assert!((2, 6, 1) >= MIN_IMMICH_VERSION);
    }

    async fn spawn_mock_http_server<F>(handler: F) -> String
    where
        F: Fn(
                String,
                String,
                Vec<(String, String)>,
                String,
            ) -> (u16, Vec<(&'static str, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
    {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };

                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.split("\r\n");
                    let req_line = lines.next().unwrap_or_default();
                    let mut req_parts = req_line.split_whitespace();
                    let method = req_parts.next().unwrap_or_default().to_string();
                    let path = req_parts.next().unwrap_or_default().to_string();

                    let mut headers = Vec::new();
                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vt = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vt.parse().unwrap_or(0);
                            }
                            headers.push((kl, vt));
                        }
                    }

                    while buf.len() < header_end + content_len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(
                        &buf[header_end..(header_end + content_len).min(buf.len())],
                    )
                    .to_string();

                    let (status, resp_headers, resp_body) = handler(method, path, headers, body);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        400 => "Bad Request",
                        404 => "Not Found",
                        409 => "Conflict",
                        412 => "Precondition Failed",
                        _ => "Error",
                    };
                    let mut resp = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
                    let has_explicit_len = resp_headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
                    for (k, v) in resp_headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if !has_explicit_len {
                        resp.push_str(&format!("Content-Length: {}\r\n", resp_body.len()));
                    }
                    resp.push_str("\r\n");
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(&resp_body).await;
                });
            }
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn sends_api_key_and_enforces_min_immich_version() {
        let ok_base = spawn_mock_http_server(|_m, path, headers, _body| {
            let api_key = headers
                .iter()
                .find(|(k, _)| k == "x-api-key")
                .map(|(_, v)| v.as_str());
            if api_key != Some("secret-key-123") {
                return (401, vec![], b"unauthorized".to_vec());
            }
            match path.as_str() {
                "/api/server/version" => (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"{"major":2,"minor":5,"patch":1}"#.to_vec(),
                ),
                "/api/users/me" => (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"{"id":"u1","name":"Alice","email":"alice@example.com"}"#.to_vec(),
                ),
                _ => (404, vec![], b"not found".to_vec()),
            }
        })
        .await;

        let client = ImmichClient::new(&ok_base, "secret-key-123", false).unwrap();
        let info = client.verify_connection().await.unwrap();
        assert_eq!(info.version, "2.5.1");
        assert_eq!(info.user_name, "Alice");

        let old_base = spawn_mock_http_server(|_m, path, _headers, _body| {
            if path == "/api/server/version" {
                (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"{"major":2,"minor":4,"patch":9}"#.to_vec(),
                )
            } else {
                (404, vec![], b"not found".to_vec())
            }
        })
        .await;

        let old_client = ImmichClient::new(&old_base, "secret-key-123", false).unwrap();
        let err = old_client.verify_connection().await.unwrap_err();
        assert!(err.contains("2.5.0"), "unexpected error: {err}");
    }

    #[test]
    fn redirect_policy_blocks_scheme_downgrade_and_cross_host_or_port_redirects() {
        let https_same = Url::parse("https://immich.example.com/api/v2").unwrap();
        let http_downgrade = Url::parse("http://immich.example.com/api/v2").unwrap();
        let cross_host = Url::parse("https://evil.example.com/steal").unwrap();
        let diff_port = Url::parse("https://immich.example.com:8443/api").unwrap();
        let non_http = Url::parse("file://immich.example.com/etc/passwd").unwrap();

        assert!(is_redirect_target_allowed(
            "immich.example.com",
            Some(443),
            true,
            &[],
            &https_same
        ));
        assert!(
            !is_redirect_target_allowed(
                "immich.example.com",
                Some(443),
                true,
                &[],
                &http_downgrade
            ),
            "https -> http downgrade must be blocked"
        );
        assert!(
            !is_redirect_target_allowed("immich.example.com", Some(443), true, &[], &cross_host),
            "cross-host redirect must be blocked"
        );
        assert!(
            !is_redirect_target_allowed("immich.example.com", Some(443), true, &[], &diff_port),
            "unexpected port redirect must be blocked"
        );
        assert!(
            !is_redirect_target_allowed("immich.example.com", Some(443), true, &[], &non_http),
            "non-http(s) redirect must be blocked"
        );

        // http -> https upgrade on standard 443 is allowed, but a subsequent https -> http
        // downgrade in the same redirect chain must be blocked
        let https_upgrade = Url::parse("https://nas.local/api/server/version").unwrap();
        let https_weird_port = Url::parse("https://nas.local:9999/api/server/version").unwrap();
        let http_after_https = Url::parse("http://nas.local:2283/api/server/version").unwrap();

        assert!(is_redirect_target_allowed(
            "nas.local",
            Some(2283),
            false,
            &[],
            &https_upgrade
        ));
        assert!(
            !is_redirect_target_allowed("nas.local", Some(2283), false, &[], &https_weird_port),
            "http -> https upgrade to arbitrary port must be blocked"
        );
        assert!(
            !is_redirect_target_allowed(
                "nas.local",
                Some(2283),
                false,
                &[https_upgrade],
                &http_after_https
            ),
            "http -> https -> http downgrade chain must be blocked"
        );
    }

    #[tokio::test]
    async fn blocks_cross_host_redirect_to_prevent_api_key_leak() {
        let base = spawn_mock_http_server(|_m, _path, _headers, _body| {
            (
                302,
                vec![("Location", "http://evil.example/steal-key".into())],
                Vec::new(),
            )
        })
        .await;

        let client = ImmichClient::new(&base, "top-secret-key", false).unwrap();
        let err = client.version_numbers().await.unwrap_err();
        assert!(
            err.contains("blocked") || err.contains("API key"),
            "cross-host redirect should be blocked, got: {err}"
        );
    }

    #[tokio::test]
    async fn get_metadata_handles_200_404_400_not_found_and_500() {
        let id_ok = "11111111-1111-1111-1111-111111111111";
        let id_404 = "22222222-2222-2222-2222-222222222222";
        let id_400 = "33333333-3333-3333-3333-333333333333";
        let id_500 = "44444444-4444-4444-4444-444444444444";

        let base = spawn_mock_http_server(move |_m, path, _headers, _body| {
            if path.contains(id_ok) {
                (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"{"key":"rapidraw","value":{"flag":"pick","rating":4},"updatedAt":"2026-11-29T10:00:00Z"}"#.to_vec(),
                )
            } else if path.contains(id_404) {
                (404, vec![], b"Not Found".to_vec())
            } else if path.contains(id_400) {
                (400, vec![], br#"{"message":"Metadata key not found"}"#.to_vec())
            } else {
                (500, vec![], b"Internal Server Error".to_vec())
            }
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();
        let entry = client
            .get_metadata(id_ok, RAPIDRAW_METADATA_KEY)
            .await
            .unwrap()
            .expect("200 returns Some");
        assert_eq!(entry.value["flag"], "pick");
        assert_eq!(entry.value["rating"], 4);

        assert!(
            client
                .get_metadata(id_404, RAPIDRAW_METADATA_KEY)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .get_metadata(id_400, RAPIDRAW_METADATA_KEY)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .get_metadata(id_500, RAPIDRAW_METADATA_KEY)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn search_metadata_merges_multiple_pages_in_order_and_filters_invalid_uuids() {
        let base = spawn_mock_http_server(|_m, path, _headers, body| {
            if path != "/api/search/metadata" {
                return (404, vec![], b"not found".to_vec());
            }
            let req: Value = serde_json::from_str(&body).unwrap_or_default();
            let page = req["page"].as_u64().unwrap_or(1);
            let resp = match page {
                1 => json!({
                    "assets": {
                        "items": [
                            {"id": "11111111-1111-1111-1111-111111111111", "type": "IMAGE", "originalFileName": "A.ARW"},
                            {"id": "not-a-valid-uuid", "type": "IMAGE", "originalFileName": "BAD.ARW"}
                        ],
                        "nextPage": "2"
                    }
                }),
                2 => json!({
                    "assets": {
                        "items": [
                            {"id": "22222222-2222-2222-2222-222222222222", "type": "IMAGE", "originalFileName": "B.ARW"}
                        ],
                        "nextPage": null
                    }
                }),
                _ => json!({
                    "assets": { "items": [], "nextPage": null }
                }),
            };
            (
                200,
                vec![("Content-Type", "application/json".into())],
                serde_json::to_vec(&resp).unwrap(),
            )
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();
        let items = client
            .search_metadata(json!({"order": "desc"}))
            .await
            .unwrap();
        let names: Vec<&str> = items
            .iter()
            .map(|a| a.original_file_name.as_str())
            .collect();
        assert_eq!(names, vec!["A.ARW", "B.ARW"]);
    }

    #[tokio::test]
    async fn fetch_thumbnail_enforces_size_cap_and_detects_mime() {
        let id_big = "11111111-1111-1111-1111-111111111111";
        let id_ok = "22222222-2222-2222-2222-222222222222";

        let base = spawn_mock_http_server(move |_m, path, _headers, _body| {
            if path.contains(id_big) {
                (
                    200,
                    vec![
                        ("Content-Type", "image/jpeg".into()),
                        ("Content-Length", (MAX_THUMBNAIL_BYTES + 1024).to_string()),
                    ],
                    Vec::new(),
                )
            } else {
                (
                    200,
                    vec![("Content-Type", "application/octet-stream".into())],
                    b"RIFF\x10\x00\x00\x00WEBPVP8 ".to_vec(),
                )
            }
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();
        let err = client.fetch_thumbnail(id_big, "preview").await.unwrap_err();
        assert!(err.contains("safety limit"), "unexpected error: {err}");

        let (bytes, mime) = client.fetch_thumbnail(id_ok, "thumbnail").await.unwrap();
        assert_eq!(mime, "image/webp");
        assert!(bytes.starts_with(b"RIFF"));
    }

    #[tokio::test]
    async fn add_and_remove_album_assets_parse_per_id_bulk_response_fail_closed() {
        let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let id_ok = "11111111-1111-4111-8111-111111111111";
        let id_perm = "22222222-2222-4222-8222-222222222222";
        let id_not_found = "33333333-3333-4333-8333-333333333333";
        let id_missing = "44444444-4444-4444-8444-444444444444";

        let expected_path = format!("/api/albums/{album_id}/assets");
        let base = spawn_mock_http_server(move |method, path, _headers, _body| {
            if path != expected_path {
                return (404, vec![], b"not found".to_vec());
            }
            match method.as_str() {
                "PUT" | "DELETE" => {
                    let resp = json!([
                        { "id": id_ok, "success": true },
                        { "id": id_perm, "success": false, "error": "no_permission" },
                        { "id": id_not_found, "success": false, "error": "not_found" }
                    ]);
                    (
                        200,
                        vec![("Content-Type", "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    )
                }
                _ => (405, vec![], b"method not allowed".to_vec()),
            }
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();
        let requested = vec![
            id_ok.to_string(),
            id_perm.to_string(),
            id_not_found.to_string(),
            id_missing.to_string(),
        ];

        for result in [
            client.add_to_album(album_id, &requested).await.unwrap(),
            client
                .remove_from_album(album_id, &requested)
                .await
                .unwrap(),
        ] {
            assert_eq!(result.succeeded_ids, vec![id_ok.to_string()]);
            assert_eq!(
                result.failed,
                vec![
                    (id_perm.to_string(), "no_permission".to_string()),
                    (id_not_found.to_string(), "not_found".to_string()),
                    (id_missing.to_string(), "unconfirmed by server".to_string()),
                ]
            );
        }
    }

    #[tokio::test]
    async fn get_metadata_captures_etag_and_conditional_put_handles_conflicts() {
        let id_412 = "11111111-1111-4111-8111-111111111111";
        let id_409 = "22222222-2222-4222-8222-222222222222";

        let base = spawn_mock_http_server(move |method, path, headers, _body| {
            if method == "GET" && path.contains(id_412) {
                return (
                    200,
                    vec![
                        ("Content-Type", "application/json".into()),
                        ("ETag", "\"etag-v1\"".into()),
                    ],
                    br#"{"key":"rapidraw","value":{"flag":"pick"},"updatedAt":"2026-11-29T10:00:00Z"}"#.to_vec(),
                );
            }
            if method == "PUT" && path.contains(id_412) {
                let if_match = headers
                    .iter()
                    .find(|(k, _)| k == "if-match")
                    .map(|(_, v)| v.as_str());
                assert_eq!(if_match, Some("\"etag-v1\""));
                return (412, vec![], b"precondition failed".to_vec());
            }
            if method == "PUT" && path.contains(id_409) {
                return (409, vec![], b"conflict".to_vec());
            }
            (404, vec![], b"not found".to_vec())
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();
        let entry = client
            .get_metadata(id_412, RAPIDRAW_METADATA_KEY)
            .await
            .unwrap()
            .expect("metadata entry");
        assert_eq!(entry.etag.as_deref(), Some("\"etag-v1\""));

        let err_412 = client
            .set_metadata_conditional(
                id_412,
                RAPIDRAW_METADATA_KEY,
                &json!({"flag": "reject"}),
                entry.etag.as_deref(),
            )
            .await
            .unwrap_err();
        assert!(
            err_412.contains("Conflict") && err_412.contains("412"),
            "expected HTTP 412 conflict error, got: {err_412}"
        );

        let err_409 = client
            .set_metadata_conditional(
                id_409,
                RAPIDRAW_METADATA_KEY,
                &json!({"flag": "reject"}),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err_409.contains("Conflict") && err_409.contains("409"),
            "expected HTTP 409 conflict error, got: {err_409}"
        );
    }

    #[test]
    fn parse_album_bulk_result_ignores_unrequested_ids_and_fails_closed_on_contradictory_duplicates()
     {
        let id_ok = "11111111-1111-4111-8111-111111111111".to_string();
        let id_conflict_1 = "22222222-2222-4222-8222-222222222222".to_string();
        let id_conflict_2 = "33333333-3333-4333-8333-333333333333".to_string();
        let id_unrequested = "99999999-9999-4999-8999-999999999999".to_string();

        let requested = vec![id_ok.clone(), id_conflict_1.clone(), id_conflict_2.clone()];
        let items = vec![
            BulkIdResponseItem {
                id: id_unrequested.clone(),
                success: true,
                error: None,
            },
            BulkIdResponseItem {
                id: id_ok.clone(),
                success: true,
                error: None,
            },
            BulkIdResponseItem {
                id: id_ok.clone(),
                success: true,
                error: None,
            },
            BulkIdResponseItem {
                id: id_conflict_1.clone(),
                success: true,
                error: None,
            },
            BulkIdResponseItem {
                id: id_conflict_1.clone(),
                success: false,
                error: Some("no_permission".to_string()),
            },
            BulkIdResponseItem {
                id: id_conflict_2.clone(),
                success: false,
                error: Some("not_found".to_string()),
            },
            BulkIdResponseItem {
                id: id_conflict_2.clone(),
                success: true,
                error: None,
            },
        ];

        let parsed = parse_album_bulk_result(&requested, items);
        assert_eq!(parsed.succeeded_ids, vec![id_ok]);
        assert!(!parsed.succeeded_ids.contains(&id_unrequested));
        assert_eq!(
            parsed.failed,
            vec![
                (id_conflict_1, "no_permission".to_string()),
                (id_conflict_2, "not_found".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn conditional_put_omits_weak_etag_and_sends_strong_etag() {
        use std::sync::{Arc, Mutex};

        let id_weak = "11111111-1111-4111-8111-111111111111";
        let id_strong = "22222222-2222-4222-8222-222222222222";
        type SeenIfMatchLog = Arc<Mutex<Vec<(String, Option<String>)>>>;
        let seen_headers: SeenIfMatchLog = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_headers);

        let base = spawn_mock_http_server(move |method, path, headers, _body| {
            if method == "GET" && path.contains(id_weak) {
                return (
                    200,
                    vec![
                        ("Content-Type", "application/json".into()),
                        ("ETag", "W/\"weak-v1\"".into()),
                    ],
                    br#"{"key":"rapidraw","value":{"flag":"pick"},"updatedAt":"2026-11-29T10:00:00Z"}"#.to_vec(),
                );
            }
            if method == "GET" && path.contains(id_strong) {
                return (
                    200,
                    vec![
                        ("Content-Type", "application/json".into()),
                        ("ETag", "\"strong-v1\"".into()),
                    ],
                    br#"{"key":"rapidraw","value":{"flag":"pick"},"updatedAt":"2026-11-29T10:00:00Z"}"#.to_vec(),
                );
            }
            if method == "PUT" {
                let if_match = headers
                    .iter()
                    .find(|(k, _)| k == "if-match")
                    .map(|(_, v)| v.clone());
                seen_srv.lock().unwrap().push((path, if_match));
                return (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"[{"key":"rapidraw","value":{"flag":"pick"},"updatedAt":"2026-11-29T10:01:00Z"}]"#.to_vec(),
                );
            }
            (404, vec![], b"not found".to_vec())
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();

        let weak_entry = client
            .get_metadata(id_weak, RAPIDRAW_METADATA_KEY)
            .await
            .unwrap()
            .expect("weak etag metadata entry");
        assert_eq!(weak_entry.etag.as_deref(), Some("W/\"weak-v1\""));

        client
            .set_metadata_conditional(
                id_weak,
                RAPIDRAW_METADATA_KEY,
                &json!({"flag": "pick"}),
                weak_entry.etag.as_deref(),
            )
            .await
            .unwrap();
        client
            .set_metadata_conditional(
                id_weak,
                RAPIDRAW_METADATA_KEY,
                &json!({"flag": "pick"}),
                Some("w/\"weak-lower\""),
            )
            .await
            .unwrap();

        let strong_entry = client
            .get_metadata(id_strong, RAPIDRAW_METADATA_KEY)
            .await
            .unwrap()
            .expect("strong etag metadata entry");
        assert_eq!(strong_entry.etag.as_deref(), Some("\"strong-v1\""));

        client
            .set_metadata_conditional(
                id_strong,
                RAPIDRAW_METADATA_KEY,
                &json!({"flag": "pick"}),
                strong_entry.etag.as_deref(),
            )
            .await
            .unwrap();

        let recorded = seen_headers.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].0.contains(id_weak));
        assert_eq!(
            recorded[0].1, None,
            "W/ weak ETag must not be sent in If-Match"
        );
        assert!(recorded[1].0.contains(id_weak));
        assert_eq!(
            recorded[1].1, None,
            "w/ weak ETag must not be sent in If-Match"
        );
        assert!(recorded[2].0.contains(id_strong));
        assert_eq!(
            recorded[2].1.as_deref(),
            Some("\"strong-v1\""),
            "strong ETag must be sent in If-Match"
        );
    }

    #[tokio::test]
    async fn huge_http_500_error_body_returns_bounded_error_snippet() {
        let asset_id = "55555555-5555-4555-8555-555555555555";
        let base = spawn_mock_http_server(|_m, _path, _headers, _body| {
            let mut payload = b"BOOM-ERROR-PREFIX: ".to_vec();
            payload.resize(2 * 1024 * 1024, b'X');
            (500, vec![("Content-Type", "text/plain".into())], payload)
        })
        .await;

        let client = ImmichClient::new(&base, "key", false).unwrap();

        let conn_err = client.verify_connection().await.unwrap_err();
        assert!(conn_err.contains("500"), "unexpected error: {conn_err}");
        assert!(
            conn_err.contains("BOOM-ERROR-PREFIX:"),
            "expected error prefix, got: {conn_err}"
        );
        assert!(
            conn_err.len() < 512,
            "error snippet must stay bounded, got {} bytes",
            conn_err.len()
        );

        let meta_err = client
            .get_metadata(asset_id, RAPIDRAW_METADATA_KEY)
            .await
            .unwrap_err();
        assert!(meta_err.contains("500"), "unexpected error: {meta_err}");
        assert!(
            meta_err.contains("BOOM-ERROR-PREFIX:"),
            "expected error prefix, got: {meta_err}"
        );
        assert!(
            meta_err.len() < 512,
            "metadata error snippet must stay bounded, got {} bytes",
            meta_err.len()
        );
    }
}
