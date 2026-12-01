//! Proxy Pilot self-update engine: GitHub Releases metadata, proxy-aware HTTPS + SHA-256
//! download, zip staging, `--apply-update` in-place replacement with automatic rollback,
//! and post-update state handoff.

use crate::workspace::UpdateChannel;
use proxy_model::{PacDraft, ProxyMode};
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;

pub const GITHUB_REPO: &str = "muidea/proxy-pilot";
pub const RELEASES_PAGE_URL: &str = "https://github.com/muidea/proxy-pilot/releases";
pub const AUTO_CHECK_DELAY: Duration = Duration::from_secs(15);
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 3600;
pub const REQUIRED_BINARIES: [&str; 3] =
    ["proxy-pilot.exe", "proxy-supervisor.exe", "proxyctl.exe"];

const MAX_REDIRECTS: usize = 5;
const MAX_API_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUMS_BYTES: usize = 256 * 1024;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_FILES: usize = 256;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(250);
const APPLY_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub prerelease: bool,
    pub published_at: String,
    pub body: String,
    pub html_url: String,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    pub sha256sums_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedUpdate {
    pub info: ReleaseInfo,
    pub staged_dir: PathBuf,
    pub sha256: String,
    pub staged_files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePlan {
    pub install_dir: PathBuf,
    pub data_dir: PathBuf,
    pub staged_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub gui_pid: u32,
    pub from_version: String,
    pub to_version: String,
    pub relaunch_background: bool,
    #[serde(default)]
    pub skip_relaunch: bool,
    pub staged_files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostUpdateState {
    pub from_version: String,
    pub to_version: String,
    pub restore_core_running: bool,
    pub restore_proxy_mode: ProxyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_pac: Option<PacDraft>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_ssh_forwards: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateResult {
    Succeeded {
        from_version: String,
        to_version: String,
    },
    Failed {
        from_version: String,
        to_version: String,
        error: String,
        rolled_back: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate { latest_checked: Option<String> },
    Available(ReleaseInfo),
}

#[derive(Clone, Debug)]
pub enum UpdateEvent {
    CheckFinished(std::result::Result<CheckOutcome, String>),
    DownloadProgress { downloaded: u64, total: Option<u64> },
    DownloadFinished(std::result::Result<StagedUpdate, String>),
}

#[derive(Clone, Debug)]
pub struct HttpClientConfig {
    pub proxy: Option<SocketAddr>,
    pub allow_insecure_http: bool,
    pub user_agent: String,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            proxy: None,
            allow_insecure_http: false,
            user_agent: format!("Proxy-Pilot/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

pub fn updates_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("updates")
}

pub fn post_update_path(data_dir: &Path) -> PathBuf {
    updates_dir(data_dir).join("post-update.json")
}

pub fn last_result_path(data_dir: &Path) -> PathBuf {
    updates_dir(data_dir).join("last-result.json")
}

pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_update_check_due(last_checked_utc: Option<u64>, now_utc: u64) -> bool {
    match last_checked_utc {
        None => true,
        Some(prev) => now_utc.saturating_sub(prev) >= AUTO_CHECK_INTERVAL_SECS,
    }
}

pub fn parse_semver(raw: &str) -> Option<semver::Version> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    semver::Version::parse(trimmed).ok()
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn expected_asset_name(version: &str) -> String {
    let clean = version.trim().trim_start_matches(['v', 'V']);
    format!("proxy-pilot-{clean}-windows-x64.zip")
}

/// Parses GitHub Releases API JSON (single object from `/releases/latest` or array from `/releases`).
pub fn select_update_release(
    json_bytes: &[u8],
    current_version_str: &str,
    channel: UpdateChannel,
) -> std::result::Result<CheckOutcome, String> {
    let current_ver = parse_semver(current_version_str)
        .ok_or_else(|| format!("无法解析当前版本号：{current_version_str}"))?;
    let releases: Vec<GitHubRelease> = if json_bytes
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace())
        == Some(b'[')
    {
        serde_json::from_slice(json_bytes)
            .map_err(|e| format!("解析 GitHub Releases 列表失败：{e}"))?
    } else {
        vec![
            serde_json::from_slice(json_bytes)
                .map_err(|e| format!("解析 GitHub Release 详情失败：{e}"))?,
        ]
    };

    let mut best_ver: Option<semver::Version> = None;
    let mut best_release: Option<ReleaseInfo> = None;

    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some(ver) = parse_semver(&rel.tag_name) else {
            continue;
        };
        let is_prerelease = rel.prerelease || !ver.pre.is_empty();
        if channel == UpdateChannel::Stable && is_prerelease {
            continue;
        }
        let version_str = ver.to_string();
        let asset_name = expected_asset_name(&version_str);
        let Some(zip_asset) = rel.assets.iter().find(|a| a.name == asset_name) else {
            continue;
        };
        let Some(sums_asset) = rel.assets.iter().find(|a| a.name == "SHA256SUMS") else {
            continue;
        };
        let replace = best_ver.as_ref().is_none_or(|b| ver > *b);
        if replace {
            best_ver = Some(ver);
            best_release = Some(ReleaseInfo {
                version: version_str,
                tag_name: rel.tag_name,
                prerelease: is_prerelease,
                published_at: rel.published_at,
                body: rel.body,
                html_url: if rel.html_url.is_empty() {
                    RELEASES_PAGE_URL.to_owned()
                } else {
                    rel.html_url
                },
                asset_name,
                asset_url: zip_asset.browser_download_url.clone(),
                asset_size: zip_asset.size,
                sha256sums_url: sums_asset.browser_download_url.clone(),
            });
        }
    }

    match (best_ver, best_release) {
        (Some(ver), Some(info)) if ver > current_ver => Ok(CheckOutcome::Available(info)),
        (Some(ver), _) => Ok(CheckOutcome::UpToDate {
            latest_checked: Some(ver.to_string()),
        }),
        _ => Ok(CheckOutcome::UpToDate {
            latest_checked: None,
        }),
    }
}

/// Extracts the lowercase 64-hex SHA-256 digest for `expected_filename` from a `SHA256SUMS` file.
pub fn parse_sha256sums(content: &str, expected_filename: &str) -> Option<String> {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash_part = parts.next()?.trim();
        let file_part = parts
            .next()?
            .trim()
            .trim_start_matches('*')
            .trim_start_matches("./");
        let basename = Path::new(file_part)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(file_part);
        if basename == expected_filename
            && hash_part.len() == 64
            && hash_part.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash_part.to_ascii_lowercase());
        }
    }
    None
}

pub fn check_updates_url(_channel: UpdateChannel) -> String {
    format!("https://api.github.com/repos/{GITHUB_REPO}/releases?per_page=20")
}

pub fn spawn_check(
    channel: UpdateChannel,
    proxy: Option<SocketAddr>,
    repaint: Option<eframe::egui::Context>,
) -> mpsc::Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let cfg = HttpClientConfig {
            proxy,
            ..Default::default()
        };
        let result = check_for_updates_sync(&check_updates_url(channel), channel, &cfg);
        let _ = tx.send(UpdateEvent::CheckFinished(result));
        if let Some(ctx) = repaint {
            ctx.request_repaint();
        }
    });
    rx
}

pub fn check_for_updates_sync(
    api_url: &str,
    channel: UpdateChannel,
    cfg: &HttpClientConfig,
) -> std::result::Result<CheckOutcome, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化网络运行时失败：{e}"))?;
    let bytes = runtime.block_on(fetch_bytes(api_url, cfg, MAX_API_BYTES))?;
    select_update_release(&bytes, env!("CARGO_PKG_VERSION"), channel)
}

pub fn spawn_download_and_stage(
    data_dir: PathBuf,
    info: ReleaseInfo,
    proxy: Option<SocketAddr>,
    cancel: Arc<AtomicBool>,
    repaint: Option<eframe::egui::Context>,
) -> mpsc::Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let cfg = HttpClientConfig {
            proxy,
            ..Default::default()
        };
        let tx_prog = tx.clone();
        let repaint_prog = repaint.clone();
        let mut last_emit = Instant::now();
        let res =
            download_and_stage_sync(&data_dir, info, &cfg, cancel, move |downloaded, total| {
                if last_emit.elapsed() >= Duration::from_millis(80)
                    || total.is_some_and(|t| downloaded >= t)
                {
                    last_emit = Instant::now();
                    let _ = tx_prog.send(UpdateEvent::DownloadProgress { downloaded, total });
                    if let Some(ctx) = &repaint_prog {
                        ctx.request_repaint();
                    }
                }
            });
        let _ = tx.send(UpdateEvent::DownloadFinished(res));
        if let Some(ctx) = repaint {
            ctx.request_repaint();
        }
    });
    rx
}

pub fn download_and_stage_sync(
    data_dir: &Path,
    info: ReleaseInfo,
    cfg: &HttpClientConfig,
    cancel: Arc<AtomicBool>,
    on_progress: impl FnMut(u64, Option<u64>),
) -> std::result::Result<StagedUpdate, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消下载更新。".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化网络运行时失败：{e}"))?;

    let sums_bytes = runtime.block_on(fetch_bytes(&info.sha256sums_url, cfg, MAX_SUMS_BYTES))?;
    let sums_text = std::str::from_utf8(&sums_bytes)
        .map_err(|_| "SHA256SUMS 文件不是有效的 UTF-8 文本。".to_owned())?;
    let expected_sha = parse_sha256sums(sums_text, &info.asset_name).ok_or_else(|| {
        format!(
            "SHA256SUMS 中未找到 {} 的有效 SHA-256 校验值。",
            info.asset_name
        )
    })?;

    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let staging_root = updates_dir(data_dir).join("staging").join(format!(
        "{}-{}-{seq}",
        info.version,
        std::process::id()
    ));
    if staging_root.exists() {
        let _ = fs::remove_dir_all(&staging_root);
    }
    fs::create_dir_all(&staging_root).map_err(|e| format!("创建更新暂存目录失败：{e}"))?;

    let zip_path = staging_root.join(&info.asset_name);
    let actual_sha = match runtime.block_on(download_to_file_with_sha256(
        &info.asset_url,
        &zip_path,
        cfg,
        cancel,
        on_progress,
    )) {
        Ok(sha) => sha,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(err);
        }
    };

    if actual_sha != expected_sha {
        let _ = fs::remove_dir_all(&staging_root);
        return Err(format!(
            "安装包 SHA-256 校验失败（期望 {expected_sha}，实际 {actual_sha}）。"
        ));
    }

    let extracted_dir = staging_root.join("extracted");
    let staged_files = match extract_and_verify_staging(&zip_path, &extracted_dir) {
        Ok(files) => files,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(err);
        }
    };
    Ok(StagedUpdate {
        info,
        staged_dir: extracted_dir,
        sha256: actual_sha,
        staged_files,
    })
}

#[derive(Clone, Debug)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_http_url(url: &str, allow_insecure_http: bool) -> std::result::Result<ParsedUrl, String> {
    let trimmed = url.trim().split('#').next().unwrap_or("");
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if allow_insecure_http && let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else if trimmed.starts_with("http://") {
        return Err("安全策略拒绝非 HTTPS 更新地址。".into());
    } else {
        return Err(format!("无效的更新 URL：{trimmed}"));
    };

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let auth = &rest[..idx];
            let tail = &rest[idx..];
            let pq = if tail.starts_with('?') {
                format!("/{tail}")
            } else {
                tail.to_owned()
            };
            (auth, pq)
        }
        None => (rest, "/".to_owned()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("URL 缺少合法主机名：{trimmed}"));
    }

    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(rest_v6) = authority.strip_prefix('[') {
        let end = rest_v6
            .find(']')
            .ok_or_else(|| format!("无效的 IPv6 主机名：{authority}"))?;
        let host = rest_v6[..end].to_owned();
        let after = &rest_v6[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("无效端口号：{p}"))?
        } else if after.is_empty() {
            default_port
        } else {
            return Err(format!("无效主机格式：{authority}"));
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("无效端口号：{p}"))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };

    if host.is_empty() {
        return Err(format!("URL 主机名为空：{trimmed}"));
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

fn resolve_redirect(
    current: &ParsedUrl,
    location: &str,
    allow_insecure_http: bool,
) -> std::result::Result<String, String> {
    let loc = location.trim();
    if loc.starts_with("https://") || loc.starts_with("http://") {
        let _ = parse_http_url(loc, allow_insecure_http)?;
        return Ok(loc.to_owned());
    }
    let scheme = if current.https { "https" } else { "http" };
    let default_port = if current.https { 443 } else { 80 };
    let host_fmt = if current.host.contains(':') {
        format!("[{}]", current.host)
    } else {
        current.host.clone()
    };
    let origin = if current.port == default_port {
        format!("{scheme}://{host_fmt}")
    } else {
        format!("{scheme}://{host_fmt}:{}", current.port)
    };
    if loc.starts_with("//") {
        let full = format!("{scheme}:{loc}");
        let _ = parse_http_url(&full, allow_insecure_http)?;
        Ok(full)
    } else if loc.starts_with('/') {
        Ok(format!("{origin}{loc}"))
    } else {
        Ok(format!("{origin}/{loc}"))
    }
}

trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

fn build_tls_connector() -> std::result::Result<TlsConnector, String> {
    static TLS_CLIENT_CONFIG: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> =
        OnceLock::new();
    let config = TLS_CLIENT_CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("初始化 TLS 协议失败：{e}"))?;
            Ok(Arc::new(
                builder.with_root_certificates(roots).with_no_client_auth(),
            ))
        })
        .clone()?;
    Ok(TlsConnector::from(config))
}

async fn connect_via_http_proxy(
    proxy: SocketAddr,
    target_host: &str,
    target_port: u16,
) -> std::result::Result<TcpStream, String> {
    let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(proxy))
        .await
        .map_err(|_| "连接本地代理超时".to_owned())?
        .map_err(|e| format!("连接本地代理失败：{e}"))?;
    let host_header = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let req = format!(
        "CONNECT {host_header} HTTP/1.1\r\nHost: {host_header}\r\nProxy-Connection: keep-alive\r\n\r\n"
    );
    timeout(IO_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "发送代理 CONNECT 请求超时".to_owned())?
        .map_err(|e| format!("发送代理 CONNECT 请求失败：{e}"))?;
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= 8192 {
            return Err("代理 CONNECT 响应头过长".into());
        }
        let n = timeout(IO_TIMEOUT, stream.read(&mut byte))
            .await
            .map_err(|_| "读取代理 CONNECT 响应超时".to_owned())?
            .map_err(|e| format!("读取代理 CONNECT 响应失败：{e}"))?;
        if n == 0 {
            return Err("代理服务器提前关闭连接".into());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let status_line = head.lines().next().unwrap_or_default();
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) {
        return Err(format!("代理 CONNECT 返回状态 {status_line}"));
    }
    Ok(stream)
}

async fn open_stream(
    parsed: &ParsedUrl,
    cfg: &HttpClientConfig,
) -> std::result::Result<Box<dyn AsyncReadWrite>, String> {
    let connect_direct = || async {
        timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((parsed.host.as_str(), parsed.port)),
        )
        .await
        .map_err(|_| format!("连接 {}:{} 超时", parsed.host, parsed.port))?
        .map_err(|e| format!("连接 {}:{} 失败：{e}", parsed.host, parsed.port))
    };
    let tcp = if let Some(proxy) = cfg.proxy {
        match connect_via_http_proxy(proxy, &parsed.host, parsed.port).await {
            Ok(s) => s,
            Err(_) => connect_direct().await?,
        }
    } else {
        connect_direct().await?
    };

    if parsed.https {
        let connector = build_tls_connector()?;
        let server_name = ServerName::try_from(parsed.host.clone())
            .map_err(|_| format!("无效 TLS 服务器名称：{}", parsed.host))?;
        let tls = timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| format!("与 {} 进行 TLS 握手超时", parsed.host))?
            .map_err(|e| format!("与 {} 进行 TLS 握手失败：{e}", parsed.host))?;
        Ok(Box::new(tls))
    } else {
        Ok(Box::new(tcp))
    }
}

struct ResponseHead {
    status: u16,
    headers: BTreeMap<String, String>,
}

async fn read_bounded_line(
    reader: &mut BufReader<Box<dyn AsyncReadWrite>>,
    max_bytes: usize,
) -> std::result::Result<Option<String>, String> {
    let mut out = Vec::new();
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        let remaining_time = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| "读取 HTTP 响应头超时".to_owned())?;
        let avail = timeout(remaining_time, reader.fill_buf())
            .await
            .map_err(|_| "读取 HTTP 响应头超时".to_owned())?
            .map_err(|e| format!("读取 HTTP 响应头失败：{e}"))?;
        if avail.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            return Err("HTTP 响应头意外中断。".into());
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len() + take > max_bytes {
                return Err("HTTP 响应头超出大小限制。".into());
            }
            out.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return String::from_utf8(out)
                .map(Some)
                .map_err(|_| "HTTP 响应头包含无效 UTF-8。".to_owned());
        }
        if out.len() + avail.len() > max_bytes {
            return Err("HTTP 响应头超出大小限制。".into());
        }
        out.extend_from_slice(avail);
        let len = avail.len();
        reader.consume(len);
    }
}

async fn send_get_and_read_head(
    url: &str,
    cfg: &HttpClientConfig,
) -> std::result::Result<(ParsedUrl, ResponseHead, BufReader<Box<dyn AsyncReadWrite>>), String> {
    let mut current_url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = parse_http_url(&current_url, cfg.allow_insecure_http)?;
        let mut stream = open_stream(&parsed, cfg).await?;
        let default_port = if parsed.https { 443 } else { 80 };
        let host_header = if parsed.port == default_port {
            if parsed.host.contains(':') {
                format!("[{}]", parsed.host)
            } else {
                parsed.host.clone()
            }
        } else if parsed.host.contains(':') {
            format!("[{}]:{}", parsed.host, parsed.port)
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: {}\r\nAccept: application/vnd.github+json, application/octet-stream, */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
            parsed.path_and_query, cfg.user_agent
        );
        timeout(IO_TIMEOUT, stream.write_all(req.as_bytes()))
            .await
            .map_err(|_| "发送 HTTPS 请求超时".to_owned())?
            .map_err(|e| format!("发送 HTTPS 请求失败：{e}"))?;

        let mut reader = BufReader::new(stream);
        let status_line = read_bounded_line(&mut reader, MAX_HEADER_BYTES)
            .await?
            .ok_or_else(|| "HTTP 响应为空或连接提前关闭。".to_owned())?;
        let mut total_header_bytes = status_line.len();
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| format!("无法解析 HTTP 响应行：{}", status_line.trim()))?;

        let mut headers = BTreeMap::new();
        for count in 0..=MAX_HEADER_COUNT {
            if count == MAX_HEADER_COUNT {
                return Err("HTTP 响应头数量超出限制。".into());
            }
            let remaining = MAX_HEADER_BYTES.saturating_sub(total_header_bytes);
            if remaining == 0 {
                return Err("HTTP 响应头超出大小限制。".into());
            }
            let line = read_bounded_line(&mut reader, remaining)
                .await?
                .ok_or_else(|| "HTTP 响应头未正常结束。".to_owned())?;
            total_header_bytes += line.len();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = headers
                .get("location")
                .ok_or_else(|| format!("HTTP {status} 响应缺少 Location 头"))?;
            current_url = resolve_redirect(&parsed, loc, cfg.allow_insecure_http)?;
            continue;
        }
        return Ok((parsed, ResponseHead { status, headers }, reader));
    }
    Err("重定向次数超过限制（最多 5 次）。".into())
}

async fn read_with_cancel(
    reader: &mut BufReader<Box<dyn AsyncReadWrite>>,
    buf: &mut [u8],
    cancel: Option<&AtomicBool>,
) -> std::result::Result<usize, String> {
    let mut waited = Duration::ZERO;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("已取消下载更新。".into());
        }
        let slice = if cancel.is_some() {
            CANCEL_POLL_SLICE.min(IO_TIMEOUT.saturating_sub(waited))
        } else {
            IO_TIMEOUT.saturating_sub(waited)
        };
        if slice.is_zero() {
            return Err("下载响应体超时".into());
        }
        match timeout(slice, reader.read(buf)).await {
            Ok(Ok(n)) => return Ok(n),
            Ok(Err(e)) => return Err(format!("下载响应体失败：{e}")),
            Err(_) => {
                waited += slice;
                if waited >= IO_TIMEOUT {
                    return Err("下载响应体超时".into());
                }
            }
        }
    }
}

async fn read_http_body<W: Write>(
    head: &ResponseHead,
    reader: &mut BufReader<Box<dyn AsyncReadWrite>>,
    sink: &mut W,
    max_bytes: Option<u64>,
    cancel: Option<&AtomicBool>,
    mut on_chunk: impl FnMut(u64, Option<u64>),
) -> std::result::Result<(), String> {
    let content_length = head
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok());
    if let (Some(limit), Some(total)) = (max_bytes, content_length)
        && total > limit
    {
        return Err("响应体积超出安全上限。".into());
    }
    let is_chunked = head
        .headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let mut written: u64 = 0;

    if is_chunked {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("已取消下载更新。".into());
            }
            let size_line = read_bounded_line(reader, 1024)
                .await?
                .ok_or_else(|| "下载连接意外中断。".to_owned())?;
            let hex = size_line
                .trim()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim();
            let chunk_len =
                usize::from_str_radix(hex, 16).map_err(|_| format!("无效的分块长度：{hex}"))?;
            if chunk_len == 0 {
                break;
            }
            let mut remaining = chunk_len;
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                let n = read_with_cancel(reader, &mut buf[..to_read], cancel).await?;
                if n == 0 {
                    return Err("下载连接意外中断。".into());
                }
                if let Some(limit) = max_bytes
                    && written.saturating_add(n as u64) > limit
                {
                    return Err("响应体积超出安全上限。".into());
                }
                sink.write_all(&buf[..n])
                    .map_err(|e| format!("写入响应数据失败：{e}"))?;
                written += n as u64;
                remaining -= n;
                on_chunk(written, content_length);
            }
            let mut crlf = [0u8; 2];
            timeout(IO_TIMEOUT, reader.read_exact(&mut crlf))
                .await
                .map_err(|_| "读取分块结束符超时".to_owned())?
                .map_err(|e| format!("读取分块结束符失败：{e}"))?;
        }
    } else {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("已取消下载更新。".into());
            }
            let max_step = if let Some(total) = content_length {
                let left = total.saturating_sub(written);
                if left == 0 {
                    break;
                }
                (left as usize).min(buf.len())
            } else {
                buf.len()
            };
            let n = read_with_cancel(reader, &mut buf[..max_step], cancel).await?;
            if n == 0 {
                if let Some(total) = content_length
                    && written < total
                {
                    return Err(format!("下载未完成（已接收 {written} / {total} 字节）。"));
                }
                break;
            }
            if let Some(limit) = max_bytes
                && written.saturating_add(n as u64) > limit
            {
                return Err("响应体积超出安全上限。".into());
            }
            sink.write_all(&buf[..n])
                .map_err(|e| format!("写入响应数据失败：{e}"))?;
            written += n as u64;
            on_chunk(written, content_length);
        }
    }
    Ok(())
}

pub async fn fetch_bytes(
    url: &str,
    cfg: &HttpClientConfig,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, String> {
    let (_parsed, head, mut reader) = send_get_and_read_head(url, cfg).await?;
    if !(200..300).contains(&head.status) {
        return Err(format!("服务器返回 HTTP 状态 {}", head.status));
    }
    let mut out = Vec::new();
    read_http_body(
        &head,
        &mut reader,
        &mut out,
        Some(max_bytes as u64),
        None,
        |_, _| {},
    )
    .await?;
    Ok(out)
}

pub async fn download_to_file_with_sha256(
    url: &str,
    dest_path: &Path,
    cfg: &HttpClientConfig,
    cancel: Arc<AtomicBool>,
    on_progress: impl FnMut(u64, Option<u64>),
) -> std::result::Result<String, String> {
    let (_parsed, head, mut reader) = send_get_and_read_head(url, cfg).await?;
    if !(200..300).contains(&head.status) {
        return Err(format!("下载更新包失败，HTTP 状态 {}", head.status));
    }
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    let part_path = dest_path.with_extension("zip.part");
    let file = fs::File::create(&part_path).map_err(|e| format!("创建临时安装包失败：{e}"))?;

    struct HashingWriter {
        file: fs::File,
        hasher: Sha256,
    }
    impl Write for HashingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.file.write(buf)?;
            self.hasher.update(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    let mut sink = HashingWriter {
        file,
        hasher: Sha256::new(),
    };
    let read_res = read_http_body(
        &head,
        &mut reader,
        &mut sink,
        Some(MAX_PACKAGE_BYTES),
        Some(&cancel),
        on_progress,
    )
    .await;
    if let Err(err) = read_res {
        drop(sink);
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }
    sink.flush()
        .map_err(|e| format!("刷新临时安装包失败：{e}"))?;
    let HashingWriter { file, hasher } = sink;
    drop(file);
    let digest = format!("{:x}", hasher.finalize());
    if dest_path.exists() {
        let _ = fs::remove_file(dest_path);
    }
    fs::rename(&part_path, dest_path).map_err(|e| format!("落盘安装包失败：{e}"))?;
    Ok(digest)
}

fn normalize_archive_rel(enclosed: &Path) -> std::result::Result<Option<PathBuf>, String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in enclosed.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| "压缩包内存在非 UTF-8 文件名。".to_owned())?;
                parts.push(s.to_owned());
            }
            Component::CurDir => {}
            _ => return Err("压缩包内包含非法路径组件（已拒绝）。".into()),
        }
    }
    if parts.first().is_some_and(|p| p == "proxy-pilot") {
        parts.remove(0);
    }
    if parts.is_empty() {
        return Ok(None);
    }
    if parts[0].eq_ignore_ascii_case("data") {
        return Err("更新包内包含禁止覆盖的 data 目录条目（已拒绝）。".into());
    }
    let mut rel = PathBuf::new();
    for p in parts {
        rel.push(p);
    }
    Ok(Some(rel))
}

pub fn sha256_file(path: &Path) -> std::result::Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn extract_and_verify_staging(
    zip_path: &Path,
    dest_dir: &Path,
) -> std::result::Result<BTreeMap<String, String>, String> {
    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir).map_err(|e| format!("清理暂存解压目录失败：{e}"))?;
    }
    fs::create_dir_all(dest_dir).map_err(|e| format!("创建暂存解压目录失败：{e}"))?;

    let file = fs::File::open(zip_path).map_err(|e| format!("打开更新包失败：{e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("解析更新 zip 失败：{e}"))?;
    if archive.len() > MAX_EXTRACTED_FILES {
        return Err("更新包内文件数量过多（已拒绝）。".into());
    }
    let mut staged_files = BTreeMap::new();
    let mut total_extracted: u64 = 0;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("读取更新包条目失败：{e}"))?;
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| "更新包包含越界路径（zip-slip 防护已拒绝）。".to_owned())?;
        let Some(rel) = normalize_archive_rel(&enclosed)? else {
            continue;
        };
        let out_path = dest_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("创建目录 {} 失败：{e}", out_path.display()))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
        }
        let mut out_file = fs::File::create(&out_path)
            .map_err(|e| format!("写入暂存文件 {} 失败：{e}", out_path.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 32 * 1024];
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| format!("解压 {} 失败：{e}", rel.display()))?;
            if n == 0 {
                break;
            }
            total_extracted = total_extracted.saturating_add(n as u64);
            if total_extracted > MAX_EXTRACTED_BYTES {
                return Err("更新包解压后总大小超出安全上限（已拒绝）。".into());
            }
            out_file
                .write_all(&buf[..n])
                .map_err(|e| format!("写入 {} 失败：{e}", rel.display()))?;
            hasher.update(&buf[..n]);
        }
        let rel_key = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        staged_files.insert(rel_key, format!("{:x}", hasher.finalize()));
    }

    for required in REQUIRED_BINARIES {
        if !staged_files.contains_key(required) {
            return Err(format!("更新包缺少必要程序文件：{required}"));
        }
    }
    Ok(staged_files)
}

pub fn probe_install_dir_writable(install_dir: &Path) -> std::result::Result<(), String> {
    let probe = install_dir.join(format!(".proxy-pilot-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!(
            "安装目录不可写（{}）：{e}；请使用管理员权限或下载新版安装包手动覆盖。",
            install_dir.display()
        )),
    }
}

pub fn prepare_update_launch(
    install_dir: &Path,
    data_dir: &Path,
    staged: &StagedUpdate,
    from_version: &str,
    relaunch_background: bool,
) -> std::result::Result<(PathBuf, PathBuf), String> {
    probe_install_dir_writable(install_dir)?;
    let runner_dir = updates_dir(data_dir).join("runner");
    fs::create_dir_all(&runner_dir).map_err(|e| format!("创建更新器目录失败：{e}"))?;
    let runner_name = if cfg!(windows) {
        "proxy-pilot-updater.exe"
    } else {
        "proxy-pilot-updater"
    };
    let runner_exe = runner_dir.join(runner_name);
    let current_exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    fs::copy(&current_exe, &runner_exe).map_err(|e| format!("复制更新器副本失败：{e}"))?;

    let backup_dir = updates_dir(data_dir).join("backup").join(from_version);
    let plan = UpdatePlan {
        install_dir: install_dir.to_path_buf(),
        data_dir: data_dir.to_path_buf(),
        staged_dir: staged.staged_dir.clone(),
        backup_dir,
        gui_pid: std::process::id(),
        from_version: from_version.to_owned(),
        to_version: staged.info.version.clone(),
        relaunch_background,
        skip_relaunch: false,
        staged_files: staged.staged_files.clone(),
    };
    let plan_path = updates_dir(data_dir).join("plan.json");
    proxy_config::write_json(&plan_path, &plan).map_err(|e| format!("写入更新计划失败：{e}"))?;
    Ok((runner_exe, plan_path))
}

pub fn spawn_detached_updater(runner_exe: &Path, plan_path: &Path) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(runner_exe);
    cmd.arg("--apply-update").arg(plan_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (0x00000008) | CREATE_NO_WINDOW (0x08000000)
        cmd.creation_flags(0x0800_0008);
    }
    cmd.spawn().map(|_| ())
}

fn append_updater_log(data_dir: &Path, msg: &str) {
    let log_path = updates_dir(data_dir).join("updater.log");
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = writeln!(f, "[{}] {msg}", current_unix_secs());
    }
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, timeout_dur: Duration) {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, WaitForSingleObject},
    };
    const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
    if pid == 0 || pid == std::process::id() {
        return;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            let ms = timeout_dur.as_millis().min(u32::MAX as u128) as u32;
            let _ = WaitForSingleObject(handle, ms);
            CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
fn wait_for_pid_exit(_pid: u32, _timeout_dur: Duration) {}

fn is_safe_install_rel(rel: &str) -> std::result::Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!("更新计划包含绝对路径：{rel}"));
    }
    let mut out = PathBuf::new();
    let mut first = true;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                if first && seg.to_string_lossy().eq_ignore_ascii_case("data") {
                    return Err(format!("拒绝修改 data 目录文件：{rel}"));
                }
                first = false;
                out.push(seg);
            }
            _ => return Err(format!("更新计划包含非法路径：{rel}")),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("更新计划包含空相对路径。".into());
    }
    Ok(out)
}

fn wait_for_target_locks(
    install_dir: &Path,
    timeout_dur: Duration,
) -> std::result::Result<(), String> {
    let deadline = Instant::now() + timeout_dur;
    loop {
        let mut locked = false;
        for name in REQUIRED_BINARIES {
            let target = install_dir.join(name);
            if target.exists()
                && fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&target)
                    .is_err()
            {
                locked = true;
                break;
            }
        }
        if !locked {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("等待旧版程序退出超时（文件仍被占用）。".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn copy_file_atomic(src: &Path, dst: &Path) -> std::result::Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目标目录 {} 失败：{e}", parent.display()))?;
    }
    let file_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = dst.with_file_name(format!(".{file_name}.new-{}-{seq}", std::process::id()));
    fs::copy(src, &tmp).map_err(|e| format!("复制文件 {} 失败：{e}", dst.display()))?;
    #[cfg(not(windows))]
    {
        fs::rename(&tmp, dst).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("替换文件 {} 失败：{e}", dst.display())
        })?;
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let source = wide_path(&tmp);
        let target = wide_path(dst);
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            if MoveFileExW(
                source.as_ptr(),
                target.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            ) != 0
            {
                break;
            }
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) || Instant::now() >= deadline {
                let _ = fs::remove_file(&tmp);
                return Err(format!("替换文件 {} 失败：{error}", dst.display()));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    Ok(())
}

fn rollback_files(
    install_dir: &Path,
    backup_dir: &Path,
    backed_up: &[PathBuf],
    newly_created: &[PathBuf],
) -> bool {
    let mut ok = true;
    for rel in newly_created {
        let dst = install_dir.join(rel);
        if dst.exists() && fs::remove_file(&dst).is_err() {
            ok = false;
        }
    }
    for rel in backed_up {
        let bak = backup_dir.join(rel);
        let dst = install_dir.join(rel);
        if copy_file_atomic(&bak, &dst).is_err() {
            ok = false;
        }
    }
    ok
}

fn relaunch_installed_app(plan: &UpdatePlan) -> std::result::Result<(), String> {
    if plan.skip_relaunch {
        return Ok(());
    }
    let exe_name = if cfg!(windows) {
        "proxy-pilot.exe"
    } else {
        "proxy-pilot"
    };
    let exe_path = plan.install_dir.join(exe_name);
    let mut cmd = std::process::Command::new(&exe_path);
    cmd.arg("--data-dir").arg(&plan.data_dir);
    if plan.relaunch_background {
        cmd.arg("--background");
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("启动新版 Proxy Pilot 失败：{e}"))
}

pub fn apply_update_from_plan(plan_path: &Path) -> std::result::Result<(), String> {
    let raw = fs::read_to_string(plan_path).map_err(|e| format!("读取更新计划失败：{e}"))?;
    let plan: UpdatePlan =
        serde_json::from_str(&raw).map_err(|e| format!("解析更新计划失败：{e}"))?;
    append_updater_log(
        &plan.data_dir,
        &format!(
            "开始应用更新 {} -> {} (install_dir={})",
            plan.from_version,
            plan.to_version,
            plan.install_dir.display()
        ),
    );

    wait_for_pid_exit(plan.gui_pid, APPLY_WAIT_TIMEOUT);
    if let Err(err) = wait_for_target_locks(&plan.install_dir, APPLY_WAIT_TIMEOUT) {
        append_updater_log(&plan.data_dir, &format!("锁定等待失败：{err}"));
        let _ = proxy_config::write_json(
            &last_result_path(&plan.data_dir),
            &UpdateResult::Failed {
                from_version: plan.from_version.clone(),
                to_version: plan.to_version.clone(),
                error: err.clone(),
                rolled_back: false,
            },
        );
        let _ = relaunch_installed_app(&plan);
        return Err(err);
    }

    // Re-verify staged files before modifying install_dir.
    let mut verified_rels = Vec::with_capacity(plan.staged_files.len());
    for (rel_str, expected_sha) in &plan.staged_files {
        let rel = match is_safe_install_rel(rel_str) {
            Ok(r) => r,
            Err(err) => {
                let _ = proxy_config::write_json(
                    &last_result_path(&plan.data_dir),
                    &UpdateResult::Failed {
                        from_version: plan.from_version.clone(),
                        to_version: plan.to_version.clone(),
                        error: err.clone(),
                        rolled_back: false,
                    },
                );
                let _ = relaunch_installed_app(&plan);
                return Err(err);
            }
        };
        let staged_file = plan.staged_dir.join(&rel);
        let actual_sha = match sha256_file(&staged_file) {
            Ok(s) => s,
            Err(err) => {
                let _ = proxy_config::write_json(
                    &last_result_path(&plan.data_dir),
                    &UpdateResult::Failed {
                        from_version: plan.from_version.clone(),
                        to_version: plan.to_version.clone(),
                        error: err.clone(),
                        rolled_back: false,
                    },
                );
                let _ = relaunch_installed_app(&plan);
                return Err(err);
            }
        };
        if &actual_sha != expected_sha {
            let err = format!("暂存文件 {} 校验不一致，已中止更新。", rel.display());
            let _ = proxy_config::write_json(
                &last_result_path(&plan.data_dir),
                &UpdateResult::Failed {
                    from_version: plan.from_version.clone(),
                    to_version: plan.to_version.clone(),
                    error: err.clone(),
                    rolled_back: false,
                },
            );
            let _ = relaunch_installed_app(&plan);
            return Err(err);
        }
        verified_rels.push(rel);
    }

    if plan.backup_dir.exists() {
        let _ = fs::remove_dir_all(&plan.backup_dir);
    }
    if let Err(err) = fs::create_dir_all(&plan.backup_dir) {
        let msg = format!("创建备份目录失败：{err}");
        let _ = proxy_config::write_json(
            &last_result_path(&plan.data_dir),
            &UpdateResult::Failed {
                from_version: plan.from_version.clone(),
                to_version: plan.to_version.clone(),
                error: msg.clone(),
                rolled_back: false,
            },
        );
        let _ = relaunch_installed_app(&plan);
        return Err(msg);
    }

    let mut backed_up = Vec::new();
    let mut newly_created = Vec::new();
    let mut apply_err: Option<String> = None;

    for rel in &verified_rels {
        let src = plan.staged_dir.join(rel);
        let dst = plan.install_dir.join(rel);
        if dst.exists() {
            let bak = plan.backup_dir.join(rel);
            if let Err(err) = copy_file_atomic(&dst, &bak) {
                apply_err = Some(format!("备份旧文件失败：{err}"));
                break;
            }
            backed_up.push(rel.clone());
        } else {
            newly_created.push(rel.clone());
        }
        if let Err(err) = copy_file_atomic(&src, &dst) {
            apply_err = Some(err);
            break;
        }
    }

    if let Some(err) = apply_err {
        let rolled_back = rollback_files(
            &plan.install_dir,
            &plan.backup_dir,
            &backed_up,
            &newly_created,
        );
        append_updater_log(
            &plan.data_dir,
            &format!("更新失败（rolled_back={rolled_back}）：{err}"),
        );
        let _ = proxy_config::write_json(
            &last_result_path(&plan.data_dir),
            &UpdateResult::Failed {
                from_version: plan.from_version.clone(),
                to_version: plan.to_version.clone(),
                error: err.clone(),
                rolled_back,
            },
        );
        let _ = relaunch_installed_app(&plan);
        return Err(err);
    }

    let _ = proxy_config::write_json(
        &last_result_path(&plan.data_dir),
        &UpdateResult::Succeeded {
            from_version: plan.from_version.clone(),
            to_version: plan.to_version.clone(),
        },
    );
    append_updater_log(&plan.data_dir, "文件替换完成，准备启动新版本。");
    relaunch_installed_app(&plan)
}

pub fn save_post_update_state(
    data_dir: &Path,
    state: &PostUpdateState,
) -> std::result::Result<(), String> {
    proxy_config::write_json(&post_update_path(data_dir), state)
        .map_err(|e| format!("保存更新前运行状态失败：{e}"))
}

pub fn take_post_update_state(data_dir: &Path) -> Option<PostUpdateState> {
    let path = post_update_path(data_dir);
    let parsed = proxy_config::optional_json(&path).ok().flatten();
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    parsed
}

pub fn take_last_update_result(data_dir: &Path) -> Option<UpdateResult> {
    let path = last_result_path(data_dir);
    let parsed = proxy_config::optional_json(&path).ok().flatten();
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    parsed
}

pub fn cleanup_update_artifacts(data_dir: &Path) {
    let base = updates_dir(data_dir);
    for sub in ["staging", "runner"] {
        let p = base.join(sub);
        if p.exists() {
            let _ = fs::remove_dir_all(&p);
        }
    }
    let plan = base.join("plan.json");
    if plan.exists() {
        let _ = fs::remove_file(&plan);
    }
    // Keep only the newest backup directory to avoid unbounded disk growth.
    let backup_root = base.join("backup");
    if let Ok(entries) = fs::read_dir(&backup_root) {
        let mut dirs: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.is_dir() {
                    let mtime = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    Some((mtime, p))
                } else {
                    None
                }
            })
            .collect();
        dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, old_dir) in dirs.into_iter().skip(1) {
            let _ = fs::remove_dir_all(old_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_releases_json(base_url: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!([
            {
                "tag_name": "v0.1.0",
                "draft": false,
                "prerelease": false,
                "published_at": "2026-01-01T00:00:00Z",
                "body": "Old release",
                "html_url": "https://github.com/muidea/proxy-pilot/releases/tag/v0.1.0",
                "assets": [
                    {
                        "name": "proxy-pilot-0.1.0-windows-x64.zip",
                        "browser_download_url": format!("{base_url}/old.zip"),
                        "size": 100
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("{base_url}/old.sums"),
                        "size": 70
                    }
                ]
            },
            {
                "tag_name": "v9.9.0-rc.1",
                "draft": false,
                "prerelease": true,
                "published_at": "2026-12-01T00:00:00Z",
                "body": "Prerelease notes",
                "html_url": "https://github.com/muidea/proxy-pilot/releases/tag/v9.9.0-rc.1",
                "assets": [
                    {
                        "name": "proxy-pilot-9.9.0-rc.1-windows-x64.zip",
                        "browser_download_url": format!("{base_url}/rc.zip"),
                        "size": 200
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("{base_url}/rc.sums"),
                        "size": 70
                    }
                ]
            },
            {
                "tag_name": "v9.8.0",
                "draft": false,
                "prerelease": false,
                "published_at": "2026-11-20T00:00:00Z",
                "body": "Stable notes",
                "html_url": "https://github.com/muidea/proxy-pilot/releases/tag/v9.8.0",
                "assets": [
                    {
                        "name": "proxy-pilot-9.8.0-windows-x64.zip",
                        "browser_download_url": format!("{base_url}/stable.zip"),
                        "size": 300
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("{base_url}/stable.sums"),
                        "size": 70
                    }
                ]
            }
        ]))
        .unwrap()
    }

    fn build_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = fs::File::create(path).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn semver_channel_filter_and_anti_downgrade() {
        let json = sample_releases_json("https://example.com");
        match select_update_release(&json, "0.1.1-rc.52", UpdateChannel::Stable).unwrap() {
            CheckOutcome::Available(info) => assert_eq!(info.version, "9.8.0"),
            other => panic!("expected stable 9.8.0, got {other:?}"),
        }
        match select_update_release(&json, "0.1.1-rc.52", UpdateChannel::Prerelease).unwrap() {
            CheckOutcome::Available(info) => assert_eq!(info.version, "9.9.0-rc.1"),
            other => panic!("expected prerelease 9.9.0-rc.1, got {other:?}"),
        }
        match select_update_release(&json, "9.9.0", UpdateChannel::Prerelease).unwrap() {
            CheckOutcome::UpToDate { latest_checked } => {
                assert_eq!(latest_checked.as_deref(), Some("9.9.0-rc.1"));
            }
            other => panic!("expected up-to-date anti-downgrade, got {other:?}"),
        }
        // Stable channel with only prereleases available should stay UpToDate (no 404 error).
        let prerelease_only = serde_json::to_vec(&serde_json::json!([
            {
                "tag_name": "v0.1.1-rc.52",
                "draft": false,
                "prerelease": true,
                "published_at": "2026-12-01T00:00:00Z",
                "body": "RC",
                "html_url": "https://github.com/muidea/proxy-pilot/releases/tag/v0.1.1-rc.52",
                "assets": [
                    {
                        "name": "proxy-pilot-0.1.1-rc.52-windows-x64.zip",
                        "browser_download_url": "https://example.com/rc.zip",
                        "size": 100
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": "https://example.com/SHA256SUMS",
                        "size": 70
                    }
                ]
            }
        ]))
        .unwrap();
        assert_eq!(
            select_update_release(&prerelease_only, "0.1.1-rc.52", UpdateChannel::Stable).unwrap(),
            CheckOutcome::UpToDate {
                latest_checked: None
            }
        );
        assert!(check_updates_url(UpdateChannel::Stable).contains("/releases?"));
    }

    #[test]
    fn sha256sums_parser_matches_target_and_rejects_malformed() {
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  other.zip\n\
                    0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef *proxy-pilot-9.8.0-windows-x64.zip\n";
        assert_eq!(
            parse_sha256sums(sums, "proxy-pilot-9.8.0-windows-x64.zip").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert!(
            parse_sha256sums(
                "nothex  proxy-pilot-9.8.0-windows-x64.zip",
                "proxy-pilot-9.8.0-windows-x64.zip"
            )
            .is_none()
        );
        assert!(parse_sha256sums(sums, "missing.zip").is_none());
    }

    #[test]
    fn zip_extraction_rejects_traversal_data_dir_and_missing_binaries() {
        let dir = tempfile::tempdir().unwrap();

        let bad_data = dir.path().join("bad-data.zip");
        build_test_zip(
            &bad_data,
            &[
                ("proxy-pilot/proxy-pilot.exe", b"gui"),
                ("proxy-pilot/proxy-supervisor.exe", b"sup"),
                ("proxy-pilot/proxyctl.exe", b"ctl"),
                ("proxy-pilot/data/config.json", b"{}"),
            ],
        );
        let err = extract_and_verify_staging(&bad_data, &dir.path().join("out1")).unwrap_err();
        assert!(err.contains("data"), "unexpected err: {err}");

        let missing_bin = dir.path().join("missing.zip");
        build_test_zip(&missing_bin, &[("proxy-pilot/proxy-pilot.exe", b"gui")]);
        let err = extract_and_verify_staging(&missing_bin, &dir.path().join("out2")).unwrap_err();
        assert!(
            err.contains("proxy-supervisor.exe"),
            "unexpected err: {err}"
        );

        let raw_trav = dir.path().join("trav.zip");
        build_test_zip(
            &raw_trav,
            &[
                ("../evil.exe", b"bad"),
                ("proxy-pilot/proxy-pilot.exe", b"gui"),
                ("proxy-pilot/proxy-supervisor.exe", b"sup"),
                ("proxy-pilot/proxyctl.exe", b"ctl"),
            ],
        );
        let err = extract_and_verify_staging(&raw_trav, &dir.path().join("out3")).unwrap_err();
        assert!(err.contains("zip-slip"), "unexpected err: {err}");
    }

    #[test]
    fn https_only_rejects_http_in_production_config() {
        let cfg = HttpClientConfig::default();
        let err =
            parse_http_url("http://example.com/pkg.zip", cfg.allow_insecure_http).unwrap_err();
        assert!(err.contains("HTTPS"));
        let cur = parse_http_url("https://github.com/a/b#frag", false).unwrap();
        assert_eq!(cur.path_and_query, "/a/b");
        let v6 = parse_http_url("https://[2001:db8::1]:8443/pkg.zip#top", false).unwrap();
        assert_eq!(v6.host, "2001:db8::1");
        assert_eq!(v6.port, 8443);
        assert_eq!(v6.path_and_query, "/pkg.zip");
        let redir_err = resolve_redirect(&cur, "http://cdn.example.com/x.zip", false).unwrap_err();
        assert!(redir_err.contains("HTTPS"));
    }

    #[test]
    fn download_and_stage_handles_redirect_sha256_mismatch_and_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("src.zip");
        build_test_zip(
            &zip_path,
            &[
                ("proxy-pilot/proxy-pilot.exe", b"new-gui"),
                ("proxy-pilot/proxy-supervisor.exe", b"new-sup"),
                ("proxy-pilot/proxyctl.exe", b"new-ctl"),
                ("proxy-pilot/VERSION.txt", b"version=9.8.0\n"),
            ],
        );
        let zip_bytes = fs::read(&zip_path).unwrap();
        let zip_sha = sha256_file(&zip_path).unwrap();
        let sums_body = format!("{zip_sha}  proxy-pilot-9.8.0-windows-x64.zip\n").into_bytes();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (addr, server_task) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let zip_bytes = zip_bytes.clone();
            let sums_body = sums_body.clone();
            let task = tokio::spawn(async move {
                for _ in 0..8 {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let zip_bytes = zip_bytes.clone();
                    let sums_body = sums_body.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if path == "/redirect.zip" {
                            let hdr = format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://{addr}/real.zip\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        } else if path == "/real.zip" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                zip_bytes.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&zip_bytes).await;
                        } else if path == "/sums" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                sums_body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&sums_body).await;
                        } else if path == "/bad.sums" {
                            let bad = format!(
                                "{}  proxy-pilot-9.8.0-windows-x64.zip\n",
                                "f".repeat(64)
                            );
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                bad.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(bad.as_bytes()).await;
                        }
                    });
                }
            });
            (addr, task)
        });

        let cfg = HttpClientConfig {
            proxy: None,
            allow_insecure_http: true,
            user_agent: "Test/1".into(),
        };
        let info = ReleaseInfo {
            version: "9.8.0".into(),
            tag_name: "v9.8.0".into(),
            prerelease: false,
            published_at: "2026-11-20T00:00:00Z".into(),
            body: "notes".into(),
            html_url: RELEASES_PAGE_URL.into(),
            asset_name: "proxy-pilot-9.8.0-windows-x64.zip".into(),
            asset_url: format!("http://{addr}/redirect.zip"),
            asset_size: zip_bytes.len() as u64,
            sha256sums_url: format!("http://{addr}/sums"),
        };

        // 1. Success via 302 redirect + progress callback
        let mut seen_progress = false;
        let staged = download_and_stage_sync(
            tmp.path(),
            info.clone(),
            &cfg,
            Arc::new(AtomicBool::new(false)),
            |dl, total| {
                if dl > 0 && total == Some(zip_bytes.len() as u64) {
                    seen_progress = true;
                }
            },
        )
        .unwrap();
        assert!(seen_progress);
        assert_eq!(staged.sha256, zip_sha);
        assert!(staged.staged_dir.join("proxy-pilot.exe").is_file());

        // 2. Mismatch SHA256SUMS is rejected
        let bad_info = ReleaseInfo {
            sha256sums_url: format!("http://{addr}/bad.sums"),
            ..info.clone()
        };
        let err = download_and_stage_sync(
            tmp.path(),
            bad_info,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err.contains("SHA-256"), "unexpected err: {err}");

        // 3. Cancellation aborts immediately
        let err = download_and_stage_sync(
            tmp.path(),
            info,
            &cfg,
            Arc::new(AtomicBool::new(true)),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err.contains("取消"), "unexpected err: {err}");

        server_task.abort();
    }

    #[test]
    fn apply_update_replaces_files_preserves_data_and_rolls_back_on_error() {
        let root = tempfile::tempdir().unwrap();
        let install_dir = root.path().join("app");
        let data_dir = install_dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(install_dir.join("proxy-pilot.exe"), b"old-gui").unwrap();
        fs::write(install_dir.join("proxy-supervisor.exe"), b"old-sup").unwrap();
        fs::write(install_dir.join("proxyctl.exe"), b"old-ctl").unwrap();
        fs::write(data_dir.join("secret.json"), b"keep-me").unwrap();

        let staged_dir = root.path().join("staged");
        fs::create_dir_all(staged_dir.join("docs")).unwrap();
        fs::write(staged_dir.join("proxy-pilot.exe"), b"new-gui").unwrap();
        fs::write(staged_dir.join("proxy-supervisor.exe"), b"new-sup").unwrap();
        fs::write(staged_dir.join("proxyctl.exe"), b"new-ctl").unwrap();
        fs::write(staged_dir.join("docs/发布说明.md"), b"notes").unwrap();

        let mut staged_files = BTreeMap::new();
        for rel in [
            "proxy-pilot.exe",
            "proxy-supervisor.exe",
            "proxyctl.exe",
            "docs/发布说明.md",
        ] {
            staged_files.insert(rel.to_owned(), sha256_file(&staged_dir.join(rel)).unwrap());
        }

        // 1. Rollback test: inject a tampered staged_files entry for docs/发布说明.md? No,
        // pre-check catches tampered sha256; test rollback during copy by pointing a staged
        // file path to a directory or missing file after pre-check? Actually even simpler:
        // create a directory at install_dir/docs/发布说明.md so remove_file fails mid-loop!
        fs::create_dir_all(install_dir.join("docs/发布说明.md")).unwrap();
        let fail_plan = UpdatePlan {
            install_dir: install_dir.clone(),
            data_dir: data_dir.clone(),
            staged_dir: staged_dir.clone(),
            backup_dir: updates_dir(&data_dir).join("backup/0.1.0"),
            gui_pid: 0,
            from_version: "0.1.0".into(),
            to_version: "9.8.0".into(),
            relaunch_background: false,
            skip_relaunch: true,
            staged_files: staged_files.clone(),
        };
        let fail_plan_path = root.path().join("fail-plan.json");
        proxy_config::write_json(&fail_plan_path, &fail_plan).unwrap();
        assert!(apply_update_from_plan(&fail_plan_path).is_err());
        assert_eq!(
            fs::read(install_dir.join("proxy-pilot.exe")).unwrap(),
            b"old-gui"
        );
        assert_eq!(fs::read(data_dir.join("secret.json")).unwrap(), b"keep-me");
        match take_last_update_result(&data_dir) {
            Some(UpdateResult::Failed { rolled_back, .. }) => assert!(rolled_back),
            other => panic!("expected Failed with rollback, got {other:?}"),
        }

        // 2. Success path after removing conflicting directory
        fs::remove_dir_all(install_dir.join("docs")).unwrap();
        let ok_plan_path = root.path().join("ok-plan.json");
        proxy_config::write_json(&ok_plan_path, &fail_plan).unwrap();
        apply_update_from_plan(&ok_plan_path).unwrap();
        assert_eq!(
            fs::read(install_dir.join("proxy-pilot.exe")).unwrap(),
            b"new-gui"
        );
        assert_eq!(
            fs::read(install_dir.join("proxy-supervisor.exe")).unwrap(),
            b"new-sup"
        );
        assert_eq!(
            fs::read(install_dir.join("proxyctl.exe")).unwrap(),
            b"new-ctl"
        );
        assert_eq!(
            fs::read(install_dir.join("docs/发布说明.md")).unwrap(),
            b"notes"
        );
        assert_eq!(fs::read(data_dir.join("secret.json")).unwrap(), b"keep-me");
        match take_last_update_result(&data_dir) {
            Some(UpdateResult::Succeeded {
                from_version,
                to_version,
            }) => {
                assert_eq!(from_version, "0.1.0");
                assert_eq!(to_version, "9.8.0");
            }
            other => panic!("expected Succeeded, got {other:?}"),
        }
    }

    #[test]
    fn http_bounds_and_prompt_stalled_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (addr, server_task) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                for _ in 0..6 {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if path == "/huge-headers" {
                            let big = "X-Pad: ".to_owned() + &"a".repeat(70 * 1024);
                            let resp = format!("HTTP/1.1 200 OK\r\n{big}\r\n\r\n");
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if path == "/too-large" {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 9999999\r\n\r\nhello";
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if path == "/stalled" {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\nabcd";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                    });
                }
            });
            (addr, task)
        });

        let cfg = HttpClientConfig {
            proxy: None,
            allow_insecure_http: true,
            user_agent: "Test/1".into(),
        };
        let hdr_err = rt
            .block_on(fetch_bytes(
                &format!("http://{addr}/huge-headers"),
                &cfg,
                1024,
            ))
            .unwrap_err();
        assert!(hdr_err.contains("响应头"), "unexpected err: {hdr_err}");

        let size_err = rt
            .block_on(fetch_bytes(&format!("http://{addr}/too-large"), &cfg, 1024))
            .unwrap_err();
        assert!(size_err.contains("上限"), "unexpected err: {size_err}");

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let dest = tmp.path().join("stalled.zip");
        let cancel_err = rt
            .block_on(download_to_file_with_sha256(
                &format!("http://{addr}/stalled"),
                &dest,
                &cfg,
                cancel,
                |_, _| {},
            ))
            .unwrap_err();
        assert!(cancel_err.contains("取消"), "unexpected err: {cancel_err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancellation waited too long: {:?}",
            started.elapsed()
        );
        assert!(!dest.with_extension("zip.part").exists());

        server_task.abort();
    }
}
