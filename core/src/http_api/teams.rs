//! Team-scoped HTTP routes: file upload, link ingestion, deletion and job status.
use super::{access::Authenticated, ApiError};
use crate::{
    service::Service,
    teams::ingest::{self, Expect},
};
use http_body_util::{BodyExt, Limited};
use hyper::{
    body::Incoming,
    header,
    Method, Request, StatusCode,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::time::Instant;

const MAX_BODY: usize = ingest::MAX_UPLOAD_BYTES;

/// Route one Team ingestion request.
pub(super) async fn dispatch(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
    started: Instant,
) -> std::result::Result<Value, ApiError> {
    let path = request.uri().path();
    match path {
        "/v1/files" => match *request.method() {
            Method::PUT => put_file(request, service, authenticated, started).await,
            Method::DELETE => delete_file(request, service, authenticated).await,
            _ => Err(method_not_allowed()),
        },
        "/v1/documents" => match *request.method() {
            Method::GET => list_documents(request, service, authenticated).await,
            _ => Err(method_not_allowed()),
        },
        "/v1/links" => match *request.method() {
            Method::POST => post_link(request, service, authenticated).await,
            _ => Err(method_not_allowed()),
        },
        "/v1/links/refresh" => match *request.method() {
            Method::POST => refresh_link(request, service, authenticated).await,
            _ => Err(method_not_allowed()),
        },
        _ if path.starts_with("/v1/ingest/jobs/") => match *request.method() {
            Method::GET => job_status(path, service, authenticated).await,
            _ => Err(method_not_allowed()),
        },
        _ => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "接口不存在",
        )),
    }
}

fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "HTTP 方法不受支持",
    )
}

/// Read the single `path` query parameter.
fn logical_path(request: &Request<Incoming>) -> std::result::Result<String, ApiError> {
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.uri()))
        .map_err(ApiError::bad)?;
    let mut path = None;
    for (key, value) in url.query_pairs() {
        if key != "path" || path.is_some() {
            return Err(ApiError::bad("仅支持一个 path 查询参数"));
        }
        path = Some(value.into_owned());
    }
    path.ok_or_else(|| ApiError::bad("缺少 path 查询参数"))
}

/// Read the optional `path` query parameter.
fn optional_logical_path(request: &Request<Incoming>) -> std::result::Result<Option<String>, ApiError> {
    if request.uri().query().is_none() {
        return Ok(None);
    }
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.uri()))
        .map_err(ApiError::bad)?;
    let mut path = None;
    for (key, value) in url.query_pairs() {
        if key != "path" || path.is_some() {
            return Err(ApiError::bad("仅支持一个 path 查询参数"));
        }
        path = Some(value.into_owned());
    }
    Ok(path)
}

/// Read the conditional revision headers of a write request.
fn expectation(request: &Request<Incoming>) -> Expect {
    if request
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == "*")
    {
        return Expect::Missing;
    }
    if let Some(value) = request
        .headers()
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
    {
        let value = value.trim().trim_matches('"').to_owned();
        if !value.is_empty() {
            return Expect::Match(value);
        }
    }
    Expect::Any
}

async fn put_file(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
    started: Instant,
) -> std::result::Result<Value, ApiError> {
    authenticated.require_write()?;
    let team = authenticated.team()?.clone();
    let path = logical_path(&request)?;
    let expect = expectation(&request);
    let bytes = tokio::time::timeout_at(
        started + Duration::from_secs(120),
        Limited::new(request.into_body(), MAX_BODY).collect(),
    )
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::REQUEST_TIMEOUT,
            "invalid_request",
            "请求体接收超时",
        )
    })?
    .map_err(|error| {
        if error.is::<http_body_util::LengthLimitError>() {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "请求体过大",
            )
        } else {
            ApiError::bad(error)
        }
    })?
    .to_bytes()
    .to_vec();
    let result = service
        .ingestor
        .write(&team_session(&team), &path, bytes, expect)
        .await
        .map_err(ApiError::bad)?;
    Ok(result.value())
}

async fn delete_file(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
) -> std::result::Result<Value, ApiError> {
    authenticated.require_delete()?;
    let team = authenticated.team()?.clone();
    let path = logical_path(&request)?;
    let result = service
        .ingestor
        .remove(&team_session(&team), &path)
        .await
        .map_err(ApiError::bad)?;
    Ok(result.value())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkRequest {
    path: String,
    url: String,
}

async fn post_link(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
) -> std::result::Result<Value, ApiError> {
    authenticated.require_write()?;
    let team = authenticated.team()?.clone();
    let input: LinkRequest = read_json(request).await?;
    let result = service
        .ingestor
        .link(&team_session(&team), &input.path, &input.url)
        .await
        .map_err(ApiError::bad)?;
    Ok(result.value())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshRequest {
    path: String,
}

async fn refresh_link(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
) -> std::result::Result<Value, ApiError> {
    authenticated.require_write()?;
    let team = authenticated.team()?.clone();
    let input: RefreshRequest = read_json(request).await?;
    let source = service
        .teams
        .source(&team.team_id, &input.path)
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::bad("该路径不是链接文档"))?;
    let url = source
        .source_url
        .ok_or_else(|| ApiError::bad("该路径没有来源地址"))?;
    let result = service
        .ingestor
        .link(&team_session(&team), &input.path, &url)
        .await
        .map_err(ApiError::bad)?;
    Ok(result.value())
}

async fn list_documents(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
) -> std::result::Result<Value, ApiError> {
    authenticated.require_read()?;
    let team = authenticated.team()?.clone();
    let requested = optional_logical_path(&request)?;
    let store = service.store.clone();
    let root = team.root.clone();
    let documents = tokio::task::spawn_blocking(move || {
        let mut documents = Vec::new();
        for file in store.files().map_err(ApiError::internal)? {
            let source = Path::new(file.source_path.as_deref().unwrap_or(file.path.as_str()));
            if !source.starts_with(&root) {
                continue;
            }
            let relative = source
                .strip_prefix(&root)
                .map(|value| value.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if let Some(prefix) = &requested {
                if !prefix.is_empty() && !relative.starts_with(prefix.as_str()) {
                    continue;
                }
            }
            documents.push(json!({
                "path": relative,
                "name": file.name,
                "index_status": file.index_status,
                "index_error": file.index_error,
            }));
        }
        Ok::<_, ApiError>(documents)
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(json!({"documents": documents}))
}

async fn job_status(
    path: &str,
    service: Arc<Service>,
    authenticated: Authenticated,
) -> std::result::Result<Value, ApiError> {
    authenticated.require_job_status()?;
    let team = authenticated.team()?.clone();
    let id = path
        .strip_prefix("/v1/ingest/jobs/")
        .unwrap_or_default()
        .to_owned();
    if id.is_empty() {
        return Err(ApiError::bad("缺少任务 ID"));
    }
    let job = service
        .teams
        .job(&id)
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "任务不存在"))?;
    if job.team_id != team.team_id {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "任务不存在",
        ));
    }
    Ok(crate::teams::job_value(&job))
}

async fn read_json<T: serde::de::DeserializeOwned>(
    request: Request<Incoming>,
) -> std::result::Result<T, ApiError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type
        .split(';')
        .next()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(ApiError::bad("Content-Type 必须为 application/json"));
    }
    let bytes = Limited::new(request.into_body(), 1024 * 1024)
        .collect()
        .await
        .map_err(ApiError::bad)?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(ApiError::bad)
}

/// Rebuild the session object that the ingestion layer expects.
fn team_session(team: &super::access::TeamAccess) -> crate::teams::TeamSession {
    crate::teams::TeamSession {
        team_id: team.team_id.clone(),
        team_name: team.team_name.clone(),
        root: team.root.clone(),
        key_id: team.key_id.clone(),
        key_name: team.key_name.clone(),
        permissions: team.permissions,
    }
}

