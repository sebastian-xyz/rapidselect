use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, redirect};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    pub file_modified_at: Option<String>,
    #[serde(default)]
    pub file_created_at: Option<String>,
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

        // Prevent `x-api-key` from ever leaking across hosts on HTTP 3xx redirects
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
            let target = attempt.url();
            let same_host = target
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(&allowed_host));
            let downgrade = base_is_https && target.scheme() != "https";
            let same_port_or_https_upgrade = target.port_or_known_default() == allowed_port
                || (!base_is_https && target.scheme() == "https");

            if !same_host || downgrade || !same_port_or_https_upgrade {
                return attempt.error(
                    "Redirect to a different host or insecure protocol blocked (API key protection).",
                );
            }
            attempt.follow()
        });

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
        let detail = response.text().await.unwrap_or_default();
        let snippet: String = detail.chars().take(240).collect();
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

    pub async fn add_to_album(&self, album_id: &str, asset_ids: &[String]) -> Result<(), String> {
        require_uuid(album_id, "album")?;
        for id in asset_ids {
            require_uuid(id, "asset")?;
        }
        if asset_ids.is_empty() {
            return Ok(());
        }
        self.send(
            self.request(Method::PUT, &format!("/albums/{album_id}/assets"))
                .json(&json!({ "ids": asset_ids })),
            "add to album",
        )
        .await
        .map(|_| ())
    }

    pub async fn remove_from_album(
        &self,
        album_id: &str,
        asset_ids: &[String],
    ) -> Result<(), String> {
        require_uuid(album_id, "album")?;
        for id in asset_ids {
            require_uuid(id, "asset")?;
        }
        if asset_ids.is_empty() {
            return Ok(());
        }
        self.send(
            self.request(Method::DELETE, &format!("/albums/{album_id}/assets"))
                .json(&json!({ "ids": asset_ids })),
            "remove from album",
        )
        .await
        .map(|_| ())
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
            return response
                .json::<ImmichMetadataEntry>()
                .await
                .map(Some)
                .map_err(|e| format!("Unexpected metadata response from Immich: {e}"));
        }

        let detail = response.text().await.unwrap_or_default();
        if status == StatusCode::NOT_FOUND
            || (status == StatusCode::BAD_REQUEST
                && detail.to_ascii_lowercase().contains("not found"))
        {
            return Ok(None);
        }

        Err(format!(
            "Immich rejected metadata read (HTTP {})",
            status.as_u16()
        ))
    }

    pub async fn set_metadata(
        &self,
        asset_id: &str,
        key: &str,
        value: &Value,
    ) -> Result<String, String> {
        require_uuid(asset_id, "asset")?;
        let entries: Vec<ImmichMetadataEntry> = self
            .json(
                self.request(Method::PUT, &format!("/assets/{asset_id}/metadata"))
                    .timeout(METADATA_TIMEOUT)
                    .json(&json!({ "items": [{ "key": key, "value": value }] })),
                "save metadata",
            )
            .await?;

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
            && len as usize > MAX_THUMBNAIL_BYTES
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
}
