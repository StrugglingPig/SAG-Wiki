//! Team-scoped ingestion: validated paths, atomic writes, link fetching and
//! incremental re-indexing through the existing indexer.
use super::{Control, IngestSource, IngestionJob, JobKind, JobStatus, TeamSession};
use crate::{
    indexer::IndexRequest,
    store::Store,
};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::{header, Client, Method, StatusCode, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    net::IpAddr,
    path::{Component, Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

/// Maximum accepted size for one uploaded document.
pub const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;
/// Maximum size for a document written through MCP.
pub const MAX_MCP_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const INDEX_WAIT_TIMEOUT: Duration = Duration::from_secs(180);
const INDEX_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Conditional write expectation carried by `If-Match` / `If-None-Match`.
#[derive(Clone, Debug, Default)]
pub enum Expect {
    #[default]
    Any,
    /// Only create; fail when the path already exists.
    Missing,
    /// Only update when the current revision equals this digest.
    Match(String),
}

/// Result of one ingestion request.
#[derive(Clone, Debug)]
pub struct IngestResult {
    pub job: IngestionJob,
    pub changed: bool,
    pub revision: Option<String>,
}

impl IngestResult {
    pub fn value(&self) -> Value {
        json!({
            "job_id": self.job.id,
            "logical_path": self.job.logical_path,
            "revision": self.revision,
            "status": self.job.status.as_str(),
            "error": self.job.error,
            "changed": self.changed,
        })
    }
}

/// How the index currently reflects one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// The file is not indexed.
    Missing,
    /// The file is indexed, but with different content.
    Stale,
    /// The file is indexed with exactly the expected content.
    Current,
}

/// Team-scoped writer.
pub struct Ingestor {
    pub control: std::sync::Arc<Control>,
    pub store: std::sync::Arc<Store>,
    pub scan: mpsc::Sender<IndexRequest>,
}

impl Ingestor {
    pub fn new(
        control: std::sync::Arc<Control>,
        store: std::sync::Arc<Store>,
        scan: mpsc::Sender<IndexRequest>,
    ) -> Self {
        Self { control, store, scan }
    }

    /// Write or replace one document inside the Team working directory.
    pub async fn write(
        &self,
        session: &TeamSession,
        logical_path: &str,
        bytes: Vec<u8>,
        expect: Expect,
    ) -> Result<IngestResult> {
        let job = self
            .control
            .create_job(&session.team_id, &session.key_id, JobKind::File, logical_path)?;
        self.write_with_job(session, logical_path, bytes, expect, job).await
    }

    /// Write a document under an existing job, so that a link ingestion
    /// reports one job instead of two.
    async fn write_with_job(
        &self,
        session: &TeamSession,
        logical_path: &str,
        bytes: Vec<u8>,
        expect: Expect,
        job: IngestionJob,
    ) -> Result<IngestResult> {
        if bytes.len() > MAX_UPLOAD_BYTES {
            bail!("单个文件不得超过 {} MiB", MAX_UPLOAD_BYTES / 1024 / 1024);
        }
        self.control.update_job(&job.id, JobStatus::Writing, None, None)?;
        let root = session.root.clone();
        let digest = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let revision = format!("sha256:{digest}");
        let outcome = {
            let bytes = bytes.clone();
            let digest = digest.clone();
            let logical = logical_path.to_owned();
            tokio::task::spawn_blocking(move || -> Result<(PathBuf, bool)> {
                let target = resolve_path(&root, &logical)?;
                if let Some(current) = current_digest(&target) {
                    match &expect {
                        Expect::Missing => bail!("目标已存在"),
                        Expect::Match(expected) => {
                            let expected = expected.trim_start_matches("sha256:");
                            if expected != current {
                                bail!("目标已被其他版本修改");
                            }
                        }
                        Expect::Any => {}
                    }
                    if current == digest {
                        return Ok((target, false));
                    }
                } else if matches!(expect, Expect::Match(_)) {
                    bail!("目标不存在");
                }
                atomic_write(&target, &bytes)?;
                Ok((target, true))
            })
            .await
            .map_err(|error| anyhow::anyhow!("写入任务失败：{error}"))?
        };
        let (target, changed) = match outcome {
            Ok(value) => value,
            Err(error) => {
                let message = format!("{error:#}");
                self.control.update_job(&job.id, JobStatus::Failed, None, Some(message.as_str()))?;
                return Err(error);
            }
        };
        if !changed {
            let job = self.finish(&job, JobStatus::Unchanged, Some(revision.as_str()), None)?;
            self.audit(session, "ingest.write", logical_path, Some(revision.as_str()))?;
            return Ok(IngestResult { job, changed: false, revision: Some(revision) });
        }
        self.request_index(&session.root, &target)?;
        self.control.update_job(&job.id, JobStatus::Indexing, Some(revision.as_str()), None)?;
        let state = self.wait_for_index(&target, &digest).await;
        let status = match &state {
            Ok(_) => JobStatus::Ready,
            Err(_) => JobStatus::Failed,
        };
        let message = state.err().map(|error| format!("{error:#}"));
        let job = self.finish(&job, status, Some(revision.as_str()), message.as_deref())?;
        if status == JobStatus::Failed {
            bail!("索引未完成：{}", message.unwrap_or_default());
        }
        self.audit(session, "ingest.write", logical_path, Some(&revision))?;
        Ok(IngestResult { job, changed: true, revision: Some(revision) })
    }

    /// Remove one document from the Team working directory.
    pub async fn remove(&self, session: &TeamSession, logical_path: &str) -> Result<IngestResult> {
        let job = self
            .control
            .create_job(&session.team_id, &session.key_id, JobKind::Delete, logical_path)?;
        let root = session.root.clone();
        let target = {
            let root = root.clone();
            let logical = logical_path.to_owned();
            tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                let target = resolve_path(&root, &logical)?;
                if !target.exists() {
                    bail!("文件不存在");
                }
                std::fs::remove_file(&target)
                    .with_context(|| format!("无法删除文件：{}", target.display()))?;
                Ok(target)
            })
            .await
            .map_err(|error| anyhow::anyhow!("删除任务失败：{error}"))?
        };
        let target = match target {
            Ok(value) => value,
            Err(error) => {
                let message = format!("{error:#}");
                self.control.update_job(&job.id, JobStatus::Failed, None, Some(message.as_str()))?;
                return Err(error);
            }
        };
        self.control.remove_source(&session.team_id, logical_path)?;
        self.request_index(&session.root, &target)?;
        self.control.update_job(&job.id, JobStatus::Indexing, None, None)?;
        let state = self.wait_for_missing(&target).await;
        let status = match &state {
            Ok(_) => JobStatus::Ready,
            Err(_) => JobStatus::Failed,
        };
        let message = state.err().map(|error| format!("{error:#}"));
        let job = self.finish(&job, status, None, message.as_deref())?;
        if status == JobStatus::Failed {
            bail!("索引未完成：{}", message.unwrap_or_default());
        }
        self.audit(session, "ingest.delete", logical_path, None)?;
        Ok(IngestResult { job, changed: true, revision: None })
    }

    /// Fetch a URL, convert it to a document and index it.
    pub async fn link(
        &self,
        session: &TeamSession,
        logical_path: &str,
        url: &str,
    ) -> Result<IngestResult> {
        let job = self
            .control
            .create_job(&session.team_id, &session.key_id, JobKind::Link, logical_path)?;
        self.control.update_job(&job.id, JobStatus::Writing, None, None)?;
        let previous = self.control.source(&session.team_id, logical_path)?;
        let fetched = match fetch(url, previous.as_ref()).await {
            Ok(value) => value,
            Err(error) => {
                let message = format!("{error:#}");
                self.control.update_job(&job.id, JobStatus::Failed, None, Some(message.as_str()))?;
                self.control.upsert_source(&IngestSource {
                    logical_path: logical_path.to_owned(),
                    team_id: session.team_id.clone(),
                    kind: "url".into(),
                    source_url: Some(url.to_owned()),
                    final_url: previous.as_ref().and_then(|s| s.final_url.clone()),
                    content_type: None,
                    etag: None,
                    last_modified: None,
                    content_hash: None,
                    fetched_at: Some(crate::store::now()),
                    status: "failed".into(),
                    error: Some(message),
                })?;
                return Err(error);
            }
        };
        let bytes = match fetched.body {
            FetchedBody::NotModified => {
                let job = self.finish(&job, JobStatus::Unchanged, None, None)?;
                return Ok(IngestResult { job, changed: false, revision: None });
            }
            FetchedBody::Body { bytes } => bytes,
        };
        let digest = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        if let Some(previous) = &previous {
            if previous.content_hash.as_deref() == Some(digest.as_str())
                && previous.etag == fetched.etag
            {
                let job = self.finish(&job, JobStatus::Unchanged, Some(&format!("sha256:{digest}")), None)?;
                return Ok(IngestResult { job, changed: false, revision: Some(format!("sha256:{digest}")) });
            }
        }
        let result = self
            .write_with_job(session, logical_path, bytes, Expect::Any, job.clone())
            .await;
        let status = result.as_ref().map(|value| value.job.status).unwrap_or(JobStatus::Failed);
        self.audit(session, "ingest.link", logical_path, Some(url))?;
        self.control.upsert_source(&IngestSource {
            logical_path: logical_path.to_owned(),
            team_id: session.team_id.clone(),
            kind: "url".into(),
            source_url: Some(url.to_owned()),
            final_url: fetched.final_url.clone(),
            content_type: fetched.content_type.clone(),
            etag: fetched.etag.clone(),
            last_modified: fetched.last_modified.clone(),
            content_hash: Some(digest),
            fetched_at: Some(crate::store::now()),
            status: match status {
                JobStatus::Ready => "current".into(),
                JobStatus::Unchanged => "current".into(),
                JobStatus::Stale => "stale".into(),
                _ => "failed".into(),
            },
            error: None,
        })?;
        result
    }

    fn finish(
        &self,
        job: &IngestionJob,
        status: JobStatus,
        revision: Option<&str>,
        error: Option<&str>,
    ) -> Result<IngestionJob> {
        self.control.update_job(&job.id, status, revision, error)?;
        Ok(self.control.job(&job.id)?.unwrap_or_else(|| job.clone()))
    }

    /// Record one data-plane action in the audit trail.
    fn audit(
        &self,
        session: &TeamSession,
        action: &str,
        target: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        self.control.audit(
            Some(&session.team_id),
            Some(&session.key_id),
            &session.key_name,
            action,
            target,
            detail.unwrap_or_default(),
        )
    }

    fn request_index(&self, root: &Path, target: &Path) -> Result<()> {
        self.scan
            .send(IndexRequest::Paths {
                root: root.to_string_lossy().into_owned(),
                paths: vec![target.to_path_buf()],
            })
            .context("索引队列已关闭")
    }

    /// Wait until the index reflects the written content.
    async fn wait_for_index(&self, target: &Path, digest: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + INDEX_WAIT_TIMEOUT;
        loop {
            match index_state(&self.store, target, digest) {
                IndexState::Current => return Ok(()),
                IndexState::Missing | IndexState::Stale => {}
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("等待索引超时");
            }
            tokio::time::sleep(INDEX_POLL_INTERVAL).await;
        }
    }

    /// Wait until the index no longer holds the removed file.
    async fn wait_for_missing(&self, target: &Path) -> Result<()> {
        let deadline = tokio::time::Instant::now() + INDEX_WAIT_TIMEOUT;
        loop {
            if index_state(&self.store, target, "").is_missing() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("等待索引超时");
            }
            tokio::time::sleep(INDEX_POLL_INTERVAL).await;
        }
    }
}

trait MissingCheck {
    fn is_missing(&self) -> bool;
}
impl MissingCheck for IndexState {
    fn is_missing(&self) -> bool {
        matches!(self, IndexState::Missing)
    }
}

/// Current state of the index for one source file.
pub fn index_state(store: &Store, path: &Path, digest: &str) -> IndexState {
    let Ok(text) = crate::store::path_text(path) else {
        return IndexState::Missing;
    };
    let db = store.connection();
    let direct: Option<String> = db
        .query_row("SELECT hash FROM documents WHERE path=?", [&text], |row| row.get(0))
        .ok();
    if let Some(hash) = direct {
        return if hash == digest { IndexState::Current } else { IndexState::Stale };
    }
    let converted: Option<(String, i64)> = db
        .query_row(
            "SELECT source_hash,valid FROM conversions WHERE source=?",
            [&text],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    if let Some((source_hash, valid)) = converted {
        if valid == 0 {
            return IndexState::Missing;
        }
        let fingerprint = source_hash.rsplit(':').next().unwrap_or(&source_hash);
        return if fingerprint == digest { IndexState::Current } else { IndexState::Stale };
    }
    IndexState::Missing
}

/// Validate a Team-relative logical path and return its absolute location.
pub fn resolve_path(root: &Path, logical_path: &str) -> Result<PathBuf> {
    let value = logical_path.trim();
    if value.is_empty() {
        bail!("路径不能为空");
    }
    if value.len() > 1024 {
        bail!("路径过长");
    }
    if value.chars().any(|c| c.is_control()) {
        bail!("路径不能包含控制字符");
    }
    if value.starts_with('/') || value.starts_with('\\') {
        bail!("路径必须是 Team 工作目录内的相对路径");
    }
    if value.contains('\0') {
        bail!("路径不能包含空字符");
    }
    // Windows drive letters and UNC prefixes are rejected on every platform so
    // that a Team key behaves the same way regardless of the host.
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        bail!("路径不能包含盘符");
    }
    let mut relative = PathBuf::new();
    for part in value.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            bail!("路径不能包含 ..");
        }
        if part.len() > 255 {
            bail!("路径片段过长");
        }
        // Reserved device names stay rejected on every platform.
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6"
                | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6"
                | "LPT7" | "LPT8" | "LPT9"
        ) {
            bail!("路径不能包含保留设备名");
        }
        relative.push(part);
    }
    if relative.as_os_str().is_empty() {
        bail!("路径不能为空");
    }
    // Every existing component must stay inside the Team root and must not be
    // a symbolic link, otherwise a link could redirect the write elsewhere.
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => current.push(part),
            _ => bail!("路径包含非法分量"),
        }
    }
    if !current.starts_with(root) {
        bail!("路径超出 Team 工作目录");
    }
    let mut probe = root.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(part) = component {
            probe.push(part);
        }
        match std::fs::symlink_metadata(&probe) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    bail!("路径不能经过符号链接");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error).context("无法校验路径"),
        }
    }
    Ok(current)
}

/// Current SHA-256 of an existing file, if it is a regular file.
fn current_digest(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Write bytes to `target` through a temporary file and an atomic rename.
fn atomic_write(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().context("路径缺少父目录")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("无法创建目录：{}", parent.display()))?;
    // Refuse to overwrite a symbolic link that appeared after validation.
    if std::fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        bail!("目标是符号链接");
    }
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(target)
        .map_err(|error| error.error)
        .with_context(|| format!("无法写入文件：{}", target.display()))?;
    Ok(())
}

/// A fetched remote document.
pub struct Fetched {
    pub body: FetchedBody,
    pub final_url: Option<String>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub enum FetchedBody {
    NotModified,
    Body { bytes: Vec<u8> },
}

/// Fetch one URL with SSRF protection, redirect validation and a size cap.
pub async fn fetch(url: &str, previous: Option<&IngestSource>) -> Result<Fetched> {
    let mut current = url.trim().to_owned();
    let client = Client::builder()
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(crate::online_import::remote::PublicDns))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(DOWNLOAD_TIMEOUT)
        .user_agent("SAG Wiki team ingestion")
        .build()?;
    for _ in 0..=MAX_REDIRECTS {
        let parsed = Url::parse(&current).context("链接地址无效")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("链接只支持 http 或 https");
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("链接不能包含账号或密码");
        }
        let host = parsed.host_str().context("链接缺少主机名")?;
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            if !crate::online_import::remote::public_ip(ip) {
                bail!("链接不能指向内网地址");
            }
        }
        let conditional = previous.filter(|source| source.final_url.as_deref() == Some(current.as_str()));
        let mut request = client.get(parsed.clone());
        if let Some(source) = conditional {
            if let Some(etag) = &source.etag {
                request = request.header(header::IF_NONE_MATCH, etag);
            }
            if let Some(modified) = &source.last_modified {
                request = request.header(header::IF_MODIFIED_SINCE, modified);
            }
        }
        let response = request.send().await.context("链接下载失败")?;
        let status = response.status();
        if status == StatusCode::NOT_MODIFIED {
            return Ok(Fetched {
                body: FetchedBody::NotModified,
                final_url: Some(current),
                content_type: None,
                etag: None,
                last_modified: None,
            });
        }
        if status.is_redirection() {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .context("重定向缺少目标地址")?;
            current = parsed.join(location)?.to_string();
            continue;
        }
        if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
            bail!("链接内容已失效");
        }
        if !status.is_success() {
            bail!("链接返回状态 {status}");
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_owned());
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_owned());
        let last_modified = response
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_owned());
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("链接下载中断")?;
            if bytes.len() + chunk.len() > MAX_UPLOAD_BYTES {
                bail!("链接内容超过 {} MiB 上限", MAX_UPLOAD_BYTES / 1024 / 1024);
            }
            bytes.extend_from_slice(&chunk);
        }
        let bytes = match content_type.as_deref() {
            Some(value) if value.to_ascii_lowercase().contains("text/html") => html_to_markdown(&bytes),
            _ => bytes,
        };
        return Ok(Fetched {
            body: FetchedBody::Body { bytes },
            final_url: Some(current),
            content_type,
            etag,
            last_modified,
        });
    }
    bail!("链接重定向次数过多");
}

/// Convert a HTML document into Markdown-like plain text.
fn html_to_markdown(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    let mut output = String::with_capacity(text.len());
    let mut rest = text.as_ref();
    while let Some(open) = rest.find('<') {
        output.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let tag = &rest[1..close];
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let closing = tag.trim_start().starts_with('/');
        match name.as_str() {
            "script" | "style" | "noscript" | "svg" => {
                // Skip the element body as well as its tags.
                let close_tag = format!("</{name}");
                let end = rest[close..]
                    .to_ascii_lowercase()
                    .find(&close_tag)
                    .map(|value| value + close)
                    .unwrap_or(rest.len());
                rest = &rest[end..];
                continue;
            }
            "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            | "section" | "article" | "header" | "footer" | "blockquote" | "pre" => {
                output.push('\n');
            }
            _ => {}
        }
        if closing && matches!(name.as_str(), "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3") {
            output.push('\n');
        }
        rest = &rest[close + 1..];
    }
    output.push_str(rest);
    let lines = output
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    format!("# {lines}\n").into_bytes()
}

/// Decode a document supplied through MCP.
pub fn decode_document(content: Option<&str>, content_base64: Option<&str>) -> Result<Vec<u8>> {
    if let Some(value) = content_base64 {
        let bytes = base64_decode(value)?;
        if bytes.len() > MAX_MCP_DOCUMENT_BYTES {
            bail!("MCP 文档不得超过 {} MiB", MAX_MCP_DOCUMENT_BYTES / 1024 / 1024);
        }
        return Ok(bytes);
    }
    let value = content.context("必须提供 content 或 content_base64")?;
    if value.len() > MAX_MCP_DOCUMENT_BYTES {
        bail!("MCP 文档不得超过 {} MiB", MAX_MCP_DOCUMENT_BYTES / 1024 / 1024);
    }
    Ok(value.as_bytes().to_vec())
}

/// Minimal standard base64 decoder.
fn base64_decode(value: &str) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(value.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for ch in value.chars() {
        if ch == '=' || ch.is_whitespace() {
            continue;
        }
        let digit = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32 + 26,
            '0'..='9' => ch as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            _ => bail!("content_base64 不是合法的 base64"),
        };
        buffer = (buffer << 6) | digit;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Ok(output)
}

/// Guess a sensible file extension for a downloaded document.
pub fn extension_for(content_type: Option<&str>) -> &'static str {
    let value = content_type.unwrap_or("").to_ascii_lowercase();
    if value.contains("html") {
        ".md"
    } else if value.contains("markdown") {
        ".md"
    } else if value.contains("json") {
        ".json"
    } else if value.contains("csv") {
        ".csv"
    } else if value.contains("pdf") {
        ".pdf"
    } else {
        ".md"
    }
}

/// HTTP method used by the ingestion routes.
pub fn method_of(method: &Method) -> bool {
    matches!(method, &Method::PUT | &Method::POST | &Method::DELETE | &Method::GET)
}
