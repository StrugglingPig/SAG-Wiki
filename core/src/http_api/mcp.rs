use super::{access::Authenticated, folders, run_search, ApiError, HttpResponse, SearchRequest};
use crate::service::Service;
use hyper::{body::Incoming, Request, StatusCode};
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData, ServerHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct ApiTools {
    service: Arc<Service>,
    authenticated: Authenticated,
    cancel: CancellationToken,
    started: Instant,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderArgs {
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    content_base64: Option<String>,
    /// Only replace the file when its current revision equals this value.
    #[serde(default)]
    if_match: Option<String>,
    /// Only create the file; fail when it already exists.
    #[serde(default)]
    if_none_match: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkArgs {
    path: String,
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    job_id: String,
}

/// Build the tool list for one caller. A legacy API key keeps the original
/// read-only pair; a Team key also receives the write and delete tools that
/// its permissions allow.
fn tools(authenticated: &Authenticated) -> Vec<Tool> {
    let mut list = vec![
        Tool::new("search", "Search indexed documents allowed by this API key and return original passages. Deep search uses the configured decision model; fast search uses the local index.", json!({
            "type":"object", "required":["query"], "additionalProperties":false,
            "properties":{
                "query":{"type":"string","minLength":1,"maxLength":2000},
                "mode":{"type":"string","enum":["deep","fast"],"default":"deep"},
                "paths":{"type":"array","items":{"type":"string"},"description":"Absolute server directory paths within this key’s allowed folders. Omit or pass [] to search all folders allowed by this key."},
                "exclude":{"type":"array","items":{"type":"string"},"description":"Glob exclusions relative to each selected directory, e.g. [\".git/**\",\"archive/\",\"*.zip\"]. Applied before retrieval and decision scoring; does not modify the index."},
                "limit":{"type":"integer","minimum":1,"maximum":100,"default":10}
            }
        }).as_object().unwrap().clone()),
        Tool::new("folders", "List this API key’s allowed folders, or immediate subfolders within an allowed directory.", json!({
            "type":"object", "additionalProperties":false,
            "properties":{"path":{"type":"string","description":"Absolute directory path on the server. Omit to list roots."}}
        }).as_object().unwrap().clone()),
    ];
    let Some(team) = &authenticated.team else {
        return list;
    };
    if team.permissions.can_read() {
        list.push(
            Tool::new("list_documents", "List the documents that this Team key can read, as paths relative to the Team working directory.", json!({
                "type":"object", "additionalProperties":false,
                "properties":{"path":{"type":"string","description":"Optional relative directory prefix, e.g. \"projects/agent-a\"."}}
            }).as_object().unwrap().clone()),
        );
    }
    if team.permissions.effective_read() {
        list.push(
            Tool::new("ingest_status", "Read the status of an ingestion job that this Team key created.", json!({
                "type":"object", "required":["job_id"], "additionalProperties":false,
                "properties":{"job_id":{"type":"string","description":"Job identifier returned by write_document or ingest_link."}}
            }).as_object().unwrap().clone()),
        );
    }
    if team.permissions.can_write() {
        list.push(
            Tool::new("write_document", "Create or replace one document inside the Team working directory. The path is relative to the Team root and identifies the document, so updating a document reuses the same path. Returns a job id; poll ingest_status until it is ready.", json!({
                "type":"object", "required":["path"], "additionalProperties":false,
                "properties":{
                    "path":{"type":"string","minLength":1,"description":"Relative path inside the Team working directory, e.g. \"projects/agent-a/report.md\"."},
                    "content":{"type":"string","description":"UTF-8 text content. Use this for Markdown, text, JSON and other textual documents."},
                    "content_base64":{"type":"string","description":"Base64 encoded bytes. Use this for binary documents up to 4 MiB."},
                    "if_match":{"type":"string","description":"Only replace the document when its current revision equals this value, e.g. \"sha256:…\"."},
                    "if_none_match":{"type":"boolean","default":false,"description":"Only create the document; fail when it already exists."}
                }
            }).as_object().unwrap().clone()),
        );
        list.push(
            Tool::new("ingest_link", "Fetch a public http or https URL, convert it to a document and index it inside the Team working directory. Returns a job id; poll ingest_status until it is ready.", json!({
                "type":"object", "required":["path","url"], "additionalProperties":false,
                "properties":{
                    "path":{"type":"string","minLength":1,"description":"Relative path inside the Team working directory for the fetched document."},
                    "url":{"type":"string","minLength":1,"description":"Public http or https address. Private and loopback addresses are rejected."}
                }
            }).as_object().unwrap().clone()),
        );
    }
    if team.permissions.can_delete() {
        list.push(
            Tool::new("delete_document", "Delete one document from the Team working directory and remove it from the index.", json!({
                "type":"object", "required":["path"], "additionalProperties":false,
                "properties":{"path":{"type":"string","minLength":1,"description":"Relative path inside the Team working directory."}}
            }).as_object().unwrap().clone()),
        );
    }
    list
}

fn annotate(mut tool: Tool, read_only: bool) -> Tool {
    let mut annotations = ToolAnnotations::default();
    annotations.read_only_hint = Some(read_only);
    annotations.destructive_hint = Some(!read_only);
    tool.annotations = Some(annotations);
    tool
}

impl ServerHandler for ApiTools {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info = Implementation::new("sag-wiki", sag_protocol::BUILD_VERSION);
        info
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools(&self.authenticated)
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut list = Vec::new();
        for tool in tools(&self.authenticated) {
            let read_only = matches!(tool.name.as_ref(), "search" | "folders" | "list_documents" | "ingest_status");
            list.push(annotate(tool, read_only));
        }
        Ok(ListToolsResult {
            tools: list,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let result = match request.name.as_ref() {
            "search" => {
                let input = serde_json::from_value::<SearchRequest>(args)
                    .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
                run_search(
                    self.service.clone(),
                    input,
                    self.authenticated.scope.clone(),
                    self.cancel.clone(),
                    self.started,
                    self.id.clone(),
                )
                .await
            }
            "folders" => {
                let input = serde_json::from_value::<FolderArgs>(args)
                    .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
                let store = self.service.store.clone();
                let access = self.authenticated.scope.clone();
                tokio::task::spawn_blocking(move || folders(&store, input.path.as_deref(), &access))
                    .await
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            }
            "list_documents" => self.list_documents(args).await,
            "write_document" => self.write_document(args).await,
            "delete_document" => self.delete_document(args).await,
            "ingest_link" => self.ingest_link(args).await,
            "ingest_status" => self.ingest_status(args).await,
            _ => return Err(ErrorData::invalid_params("Unknown tool", None)),
        };
        Ok(match result {
            Ok(value) => CallToolResult::structured(value),
            Err(e) => CallToolResult::structured_error(json!({"code":e.code,"message":e.message})),
        }
        .into())
    }
}

impl ApiTools {
    fn team(&self) -> Result<crate::teams::TeamSession, ApiError> {
        let team = self.authenticated.team()?;
        Ok(crate::teams::TeamSession {
            team_id: team.team_id.clone(),
            team_name: team.team_name.clone(),
            root: team.root.clone(),
            key_id: team.key_id.clone(),
            key_name: team.key_name.clone(),
            permissions: team.permissions,
        })
    }

    async fn list_documents(
        &self,
        args: Value,
    ) -> std::result::Result<Value, ApiError> {
        self.authenticated.require_read()?;
        let input = serde_json::from_value::<ListArgs>(args)
            .map_err(|error| ApiError::bad(error.to_string()))?;
        let team = self.team()?;
        let store = self.service.store.clone();
        let root = team.root.clone();
        let prefix = input.path.map(|value| value.trim().trim_matches('/').to_owned());
        let documents = tokio::task::spawn_blocking(move || {
            let mut documents = Vec::new();
            for file in store.files().map_err(ApiError::internal)? {
                let source = std::path::Path::new(file.source_path.as_deref().unwrap_or(file.path.as_str()));
                if !source.starts_with(&root) {
                    continue;
                }
                let relative = source
                    .strip_prefix(&root)
                    .map(|value| value.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if let Some(prefix) = &prefix {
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

    async fn write_document(&self, args: Value) -> std::result::Result<Value, ApiError> {
        self.authenticated.require_write()?;
        let input = serde_json::from_value::<WriteArgs>(args)
            .map_err(|error| ApiError::bad(error.to_string()))?;
        let bytes = crate::teams::ingest::decode_document(
            input.content.as_deref(),
            input.content_base64.as_deref(),
        )
        .map_err(ApiError::bad)?;
        let expect = if input.if_none_match {
            crate::teams::ingest::Expect::Missing
        } else if let Some(revision) = input.if_match.as_deref() {
            crate::teams::ingest::Expect::Match(revision.to_owned())
        } else {
            crate::teams::ingest::Expect::Any
        };
        let team = self.team()?;
        let result = self
            .service
            .ingestor
            .write(&team, &input.path, bytes, expect)
            .await
            .map_err(ApiError::bad)?;
        Ok(result.value())
    }

    async fn delete_document(&self, args: Value) -> std::result::Result<Value, ApiError> {
        self.authenticated.require_delete()?;
        let input = serde_json::from_value::<DeleteArgs>(args)
            .map_err(|error| ApiError::bad(error.to_string()))?;
        let team = self.team()?;
        let result = self
            .service
            .ingestor
            .remove(&team, &input.path)
            .await
            .map_err(ApiError::bad)?;
        Ok(result.value())
    }

    async fn ingest_link(&self, args: Value) -> std::result::Result<Value, ApiError> {
        self.authenticated.require_write()?;
        let input = serde_json::from_value::<LinkArgs>(args)
            .map_err(|error| ApiError::bad(error.to_string()))?;
        let team = self.team()?;
        let result = self
            .service
            .ingestor
            .link(&team, &input.path, &input.url)
            .await
            .map_err(ApiError::bad)?;
        Ok(result.value())
    }

    async fn ingest_status(&self, args: Value) -> std::result::Result<Value, ApiError> {
        self.authenticated.require_job_status()?;
        let input = serde_json::from_value::<StatusArgs>(args)
            .map_err(|error| ApiError::bad(error.to_string()))?;
        let team = self.team()?;
        let job = self
            .service
            .teams
            .job(&input.job_id)
            .map_err(ApiError::internal)?
            .ok_or_else(|| {
                ApiError::new(StatusCode::NOT_FOUND, "not_found", "任务不存在")
            })?;
        if job.team_id != team.team_id {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "任务不存在",
            ));
        }
        Ok(crate::teams::job_value(&job))
    }
}

/// The `Host` headers that may reach the MCP endpoint.
///
/// The loopback names of the running service are always allowed. A
/// self-hosted deployment that publishes the endpoint under its own domain
/// declares the public names through `SAG_MCP_ALLOWED_HOSTS`, a
/// comma-separated list of hosts or `host:port` pairs. Without it the
/// endpoint only answers on the local machine, which keeps a default
/// installation from being reachable through an unexpected name.
pub(super) fn allowed_hosts(local: SocketAddr) -> Vec<String> {
    let mut hosts = allowed_host_names(&local.to_string(), "");
    if local.ip().is_loopback() {
        hosts.push(format!("localhost:{}", local.port()));
    }
    hosts.extend(configured_host_names(
        &std::env::var("SAG_MCP_ALLOWED_HOSTS").unwrap_or_default(),
    ));
    hosts
}

/// The host names the MCP endpoint answers on.
///
/// The management console publishes this list so that a client can be
/// configured with the public name of a self-hosted deployment.
pub(super) fn allowed_host_names(local: &str, configured: &str) -> Vec<String> {
    let mut hosts = vec![local.to_owned()];
    hosts.extend(configured_host_names(configured));
    hosts
}

/// Split the configured names into the hosts the endpoint answers on.
fn configured_host_names(configured: &str) -> Vec<String> {
    configured
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The `Origin` headers that may reach the MCP endpoint.
///
/// Browser based clients send an origin. The list stays empty unless
/// `SAG_MCP_ALLOWED_ORIGINS` names them, and an empty list keeps the stricter
/// behaviour of rejecting every origin.
fn allowed_origins() -> Vec<String> {
    std::env::var("SAG_MCP_ALLOWED_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) async fn handle(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
    cancel: CancellationToken,
    started: Instant,
    id: &str,
    local: SocketAddr,
) -> Result<HttpResponse, ApiError> {
    let handler = ApiTools {
        service,
        authenticated,
        cancel: cancel.clone(),
        started,
        id: id.into(),
    };
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_cancellation_token(cancel)
        .with_allowed_hosts(allowed_hosts(local))
        .enforce_origin_validation()
        .with_max_request_body_bytes(crate::teams::ingest::MAX_MCP_DOCUMENT_BYTES * 2);
    let origins = allowed_origins();
    if !origins.is_empty() {
        config = config.with_allowed_origins(origins);
    }
    let transport = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    let mut response =
        tokio::time::timeout_at(started + Duration::from_secs(65), transport.handle(request))
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::REQUEST_TIMEOUT,
                    "request_timeout",
                    "MCP 请求超时",
                )
            })?;
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mcp_endpoint_answers_on_the_local_names_by_default() {
        let local: SocketAddr = "127.0.0.1:24681".parse().unwrap();
        assert_eq!(
            allowed_hosts(local),
            vec!["127.0.0.1:24681".to_owned(), "localhost:24681".to_owned()]
        );
    }

    #[test]
    fn a_deployment_can_declare_its_public_names() {
        let local: SocketAddr = "127.0.0.1:24681".parse().unwrap();
        assert_eq!(
            allowed_host_names(
                "127.0.0.1:24681",
                "api.embedlore.com, mcp.embedlore.com"
            ),
            vec![
                "127.0.0.1:24681".to_owned(),
                "api.embedlore.com".to_owned(),
                "mcp.embedlore.com".to_owned(),
            ]
        );
    }

    #[test]
    fn blank_entries_in_the_configured_names_are_ignored() {
        assert_eq!(
            allowed_host_names("127.0.0.1:24681", " , api.embedlore.com , "),
            vec![
                "127.0.0.1:24681".to_owned(),
                "api.embedlore.com".to_owned(),
            ]
        );
    }
}
