//! Administrative surface for Team and TeamKey management.
//!
//! The admin plane is separate from the ordinary web pages and from the agent
//! data plane: it is guarded by its own administrator password and a short
//! lived session token that the browser sends in a custom header.
use super::{response, ApiError, ApiService, HttpResponse};
use crate::service::Service;
use sag_protocol::teams::TeamAction;
use http_body_util::{BodyExt, Limited};
use hyper::{
    body::Incoming,
    Method, Request, StatusCode,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
};

const ADMIN_TOKEN_HEADER: &str = "x-sag-admin-token";
const MAX_ADMIN_BODY: usize = 256 * 1024;
const LOGIN_WINDOW_MS: i64 = 5 * 60 * 1000;
const LOGIN_MAX_FAILURES: u32 = 8;

/// Does this path belong to the administrative plane?
pub(super) fn owns(path: &str) -> bool {
    path == "/admin/session" || path.starts_with("/admin/api/")
}

/// Route one administrative request.
pub(super) async fn handle(
    request: Request<Incoming>,
    service: Option<Arc<Service>>,
    api: &ApiService,
    local: SocketAddr,
    id: &str,
) -> HttpResponse {
    match route(request, service, api, local).await {
        Ok(value) => value,
        Err(error) => error.response(id),
    }
}

async fn route(
    request: Request<Incoming>,
    service: Option<Arc<Service>>,
    api: &ApiService,
    local: SocketAddr,
) -> Result<HttpResponse, ApiError> {
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or("").to_owned();
    if path == "/admin/session" {
        return match *request.method() {
            Method::GET => Ok(response(
                StatusCode::OK,
                json!({
                    "configured": api.teams.admin_password_configured().map_err(ApiError::internal)?,
                }),
            )),
            Method::POST => create_session(request, api, local).await,
            Method::DELETE => {
                if let Some(token) = admin_token(&request) {
                    let _ = api.teams.delete_admin_session(&token);
                }
                Ok(response(StatusCode::OK, json!({"closed": true})))
            }
            _ => Err(method_not_allowed()),
        };
    }
    let Some(service) = service else {
        return Err(ApiError::stopped());
    };
    let token = admin_token(&request).ok_or_else(ApiError::unauthorized)?;
    if !api
        .teams
        .validate_admin_session(&token)
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::unauthorized());
    }
    let segments = path
        .strip_prefix("/admin/api/")
        .unwrap_or_default()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    match segments.as_slice() {
        ["status"] => Ok(response(
            StatusCode::OK,
            json!({
                "admin_password_configured": api.teams.admin_password_configured().map_err(ApiError::internal)?,
                "api": api.status().map_err(ApiError::internal)?,
                // The administration page follows the theme of the application.
                "theme": service.store.settings().map_err(ApiError::internal)?.theme,
            }),
        )),
        ["teams"] => match *request.method() {
            Method::GET => Ok(response(StatusCode::OK, crate::teams::act(&api.teams, &service, TeamAction::List).map_err(ApiError::bad)?)),
            Method::POST => {
                let input: Value = read_json(request).await?;
                let name = input
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let value = crate::teams::act(&api.teams, &service, TeamAction::Create { name }).map_err(ApiError::bad)?;
                Ok(response(StatusCode::OK, value))
            }
            _ => Err(method_not_allowed()),
        },
        ["teams", id] => match *request.method() {
            Method::PATCH => {
                let input: Value = read_json(request).await?;
                if let Some(name) = input.get("name").and_then(|value| value.as_str()) {
                    crate::teams::act(&api.teams, &service, TeamAction::Rename { id: id.to_string(), name: name.to_string() }).map_err(ApiError::bad)?;
                }
                if input
                    .get("archived")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                {
                    crate::teams::act(&api.teams, &service, TeamAction::Archive { id: id.to_string() }).map_err(ApiError::bad)?;
                }
                Ok(response(StatusCode::OK, json!({"updated": true})))
            }
            _ => Err(method_not_allowed()),
        },
        ["teams", id, "keys"] => match *request.method() {
            Method::GET => Ok(response(
                StatusCode::OK,
                crate::teams::act(&api.teams, &service, TeamAction::ListKeys { team_id: id.to_string() }).map_err(ApiError::bad)?,
            )),
            Method::POST => {
                let input: Value = read_json(request).await?;
                let name = input
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let permissions = input.get("permissions").cloned().unwrap_or(json!({
                    "read": true, "write": false, "delete": false
                }));
                let permissions: sag_protocol::teams::Permissions =
                    serde_json::from_value(permissions).map_err(ApiError::bad)?;
                let value = crate::teams::act(
                    &api.teams,
                    &service,
                    TeamAction::CreateKey {
                        team_id: id.to_string(),
                        name,
                        permissions,
                    },
                ).map_err(ApiError::bad)?;
                Ok(response(StatusCode::OK, value))
            }
            _ => Err(method_not_allowed()),
        },
        ["teams", _id, "keys", key_id] => match *request.method() {
            Method::PATCH => {
                let input: Value = read_json(request).await?;
                let status = input
                    .get("status")
                    .and_then(|value| value.as_str())
                    .unwrap_or("active");
                let status = match status {
                    "active" => sag_protocol::teams::KeyStatus::Active,
                    "disabled" => sag_protocol::teams::KeyStatus::Disabled,
                    "deleted" => sag_protocol::teams::KeyStatus::Deleted,
                    _ => return Err(ApiError::bad("无效的 Key 状态")),
                };
                let value = crate::teams::act(
                    &api.teams,
                    &service,
                    TeamAction::SetKeyStatus { key_id: key_id.to_string(), status },
                ).map_err(ApiError::bad)?;
                Ok(response(StatusCode::OK, value))
            }
            Method::DELETE => {
                let value = crate::teams::act(
                    &api.teams,
                    &service,
                    TeamAction::RevokeKey { key_id: key_id.to_string() },
                ).map_err(ApiError::bad)?;
                Ok(response(StatusCode::OK, value))
            }
            _ => Err(method_not_allowed()),
        },
        ["audit"] => {
            // The query string of the real request decides the filter; parsing
            // a fixed URL would silently drop every parameter.
            let url = reqwest::Url::parse(&format!("http://localhost/admin/api/audit?{query}"))
                .map_err(ApiError::bad)?;
            let mut team_id = None;
            let mut limit = None;
            for (key, value) in url.query_pairs() {
                match key.as_ref() {
                    "team_id" => team_id = Some(value.into_owned()),
                    "limit" => limit = value.parse::<usize>().ok(),
                    _ => {}
                }
            }
            Ok(response(
                StatusCode::OK,
                crate::teams::act(&api.teams, &service, TeamAction::Audit { team_id, limit }).map_err(ApiError::bad)?,
            ))
        }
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

fn admin_token(request: &Request<Incoming>) -> Option<String> {
    request
        .headers()
        .get(ADMIN_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

async fn create_session(
    request: Request<Incoming>,
    api: &ApiService,
    local: SocketAddr,
) -> Result<HttpResponse, ApiError> {
    let ip = client_ip(&request, local);
    if api.admin_locked(ip) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "登录尝试过于频繁，请稍后再试",
        ));
    }
    let input: Value = read_json(request).await?;
    let password = input
        .get("password")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let ok = api
        .teams
        .verify_admin_password(password)
        .map_err(ApiError::internal)?;
    if !ok {
        api.admin_failed(ip);
        return Err(ApiError::unauthorized());
    }
    api.admin_succeeded(ip);
    let (token, expires_at) = api.teams.create_admin_session().map_err(ApiError::internal)?;
    Ok(response(
        StatusCode::OK,
        json!({"token": token, "expires_at": expires_at}),
    ))
}

fn client_ip(request: &Request<Incoming>, local: SocketAddr) -> IpAddr {
    request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next()?.trim().parse::<IpAddr>().ok())
        .unwrap_or(local.ip())
}

async fn read_json(request: Request<Incoming>) -> Result<Value, ApiError> {
    let bytes = Limited::new(request.into_body(), MAX_ADMIN_BODY)
        .collect()
        .await
        .map_err(ApiError::bad)?
        .to_bytes();
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(ApiError::bad)
}

/// In-memory login throttling for the administrator password.
#[derive(Default)]
pub(crate) struct AdminThrottle {
    entries: Mutex<HashMap<IpAddr, (u32, i64)>>,
}

impl AdminThrottle {
    pub(crate) fn locked(&self, ip: IpAddr) -> bool {
        let mut entries = self.entries.lock().unwrap();
        let Some((failures, last)) = entries.get(&ip).copied() else {
            return false;
        };
        if crate::store::now() - last > LOGIN_WINDOW_MS {
            entries.remove(&ip);
            return false;
        }
        failures >= LOGIN_MAX_FAILURES
    }
    pub(crate) fn failed(&self, ip: IpAddr) {
        let mut entries = self.entries.lock().unwrap();
        let stamp = crate::store::now();
        let entry = entries.entry(ip).or_insert((0, stamp));
        if stamp - entry.1 > LOGIN_WINDOW_MS {
            *entry = (0, stamp);
        }
        entry.0 += 1;
        entry.1 = stamp;
    }
    pub(crate) fn succeeded(&self, ip: IpAddr) {
        self.entries.lock().unwrap().remove(&ip);
    }
}
