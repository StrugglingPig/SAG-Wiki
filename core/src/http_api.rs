//! Public, read-only HTTP entry point; management stays on authenticated local RPC.
use crate::{
    sag_mcp::SagTools,
    service::Service,
    store::{self, Store},
    teams::Control,
};
use anyhow::{bail, Context, Result};
use http_body_util::{combinators::BoxBody, BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use sag_protocol::ApiAction;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

mod access;
use access::{Authenticated, KeyScope};
mod admin;
mod mcp;
mod teams;
mod web;

#[derive(Clone, Serialize, Deserialize)]
struct Key {
    id: String,
    name: String,
    prefix: String,
    created_at: i64,
    digest: Vec<u8>,
    #[serde(default)]
    scope: KeyScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    #[serde(skip)]
    cancel: CancellationToken,
}
#[derive(Clone, Serialize, Deserialize)]
struct Config {
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_code: Option<String>,
    #[serde(default)]
    web_allow_anonymous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_external_url: Option<String>,
    #[serde(skip)]
    api_cancel: CancellationToken,
    #[serde(skip)]
    web_cancel: CancellationToken,
    host: String,
    port: u16,
    keys: Vec<Key>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            web_code: None,
            web_allow_anonymous: cfg!(target_os = "linux"),
            web_external_url: None,
            api_cancel: CancellationToken::new(),
            web_cancel: CancellationToken::new(),
            host: "0.0.0.0".into(),
            port: 24681,
            keys: vec![],
        }
    }
}
struct Running {
    host: String,
    port: u16,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}
pub struct ApiService {
    data: PathBuf,
    config: Mutex<Config>,
    running: Mutex<Option<Running>>,
    last_error: Mutex<Option<String>>,
    gate: tokio::sync::Mutex<()>,
    /// Team control plane used to authenticate Team keys.
    pub(crate) teams: std::sync::Arc<Control>,
    /// In-flight request cancellation per Team key, so a revoked key stops
    /// working immediately instead of at the next authentication.
    team_cancels: Mutex<std::collections::HashMap<String, CancellationToken>>,
    /// Login throttling for the administrator password.
    admin_throttle: admin::AdminThrottle,
}
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("缺少配置目录")?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    crate::server::windows_permissions::protect(file.path())?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}
fn load(data: &Path) -> Result<Config> {
    match std::fs::read(data.join("http-api.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("API 配置无效")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn copy_relocated_config(
    source: &Path,
    target: &Path,
    relocate: impl Fn(&Path) -> Option<std::path::PathBuf>,
) -> Result<()> {
    let mut config: Config = serde_json::from_slice(&std::fs::read(source)?).context("API 配置无效")?;
    for key in &mut config.keys {
        key.scope.relocate(&relocate)?;
    }
    write_private(target, &serde_json::to_vec_pretty(&config)?)
}
pub fn offline_status(data: &Path) -> Result<Value> {
    let config = load(data)?;
    validate_address(&config.host, config.port)?;
    status_value(&config, false, None, crate::api_autostart::enabled(data)?)
}
pub fn stop_offline(data: &Path) -> Result<Value> {
    // Take the same process lock as server startup to avoid racing a launch.
    std::fs::create_dir_all(data)?;
    let _lock = crate::cli_service::lock_instance(data)?;
    let mut config = load(data)?;
    config.enabled = false;
    write_private(
        &data.join("http-api.json"),
        &serde_json::to_vec_pretty(&config)?,
    )?;
    offline_status(data)
}
fn status_value(
    c: &Config,
    running: bool,
    last_error: Option<String>,
    autostart: bool,
) -> Result<Value> {
    let ip: IpAddr = c.host.parse().expect("stored API address validated");
    let local = if ip.is_unspecified() {
        if ip.is_ipv4() {
            "127.0.0.1".into()
        } else {
            "[::1]".into()
        }
    } else if ip.is_ipv6() {
        format!("[{ip}]")
    } else {
        ip.to_string()
    };
    let mut lan = vec![];
    // Enumerate interfaces locally; no public network request is used.
    let addresses = if ip.is_unspecified() {
        if_addrs::get_if_addrs().map(|ifs| ifs.into_iter().map(|i| i.ip()).collect::<Vec<_>>())
    } else {
        Ok(vec![ip])
    };
    for addr in addresses? {
        if addr.is_loopback() || addr.is_unspecified() || addr.is_ipv4() != ip.is_ipv4() {
            continue;
        }
        let host = if addr.is_ipv6() {
            format!("[{addr}]")
        } else {
            addr.to_string()
        };
        lan.push(format!("http://{host}:{}", c.port));
    }
    lan.sort();
    lan.dedup();
    Ok(
        json!({"enabled":c.enabled,"running":c.enabled&&running,"web_enabled":c.web_code.is_some(),"web_running":c.web_code.is_some()&&running,"web_access_code_required":!c.web_allow_anonymous,"web_external_url":c.web_external_url,"host":c.host,"port":c.port,"local_url":format!("http://{local}:{}",c.port),"lan_urls":lan,"key_count":c.keys.len(),"autostart":autostart,"last_error":last_error,"mcp_allowed_hosts":crate::http_api::mcp::allowed_host_names(&format!("{}:{}",c.host,c.port),&std::env::var("SAG_MCP_ALLOWED_HOSTS").unwrap_or_default())}),
    )
}
impl ApiService {
    pub fn open(data: &Path) -> Result<Arc<Self>> {
        let teams = Control::open(data)?;
        Self::open_with(data, teams)
    }

    pub fn open_with(data: &Path, teams: std::sync::Arc<Control>) -> Result<Arc<Self>> {
        let config = load(data)?;
        validate_address(&config.host, config.port)?;
        Ok(Arc::new(Self {
            data: data.into(),
            config: Mutex::new(config),
            running: Mutex::new(None),
            last_error: Mutex::new(None),
            gate: tokio::sync::Mutex::new(()),
            teams,
            team_cancels: Mutex::new(std::collections::HashMap::new()),
            admin_throttle: admin::AdminThrottle::default(),
        }))
    }

    pub(crate) fn admin_locked(&self, ip: std::net::IpAddr) -> bool {
        self.admin_throttle.locked(ip)
    }
    pub(crate) fn admin_failed(&self, ip: std::net::IpAddr) {
        self.admin_throttle.failed(ip)
    }
    pub(crate) fn admin_succeeded(&self, ip: std::net::IpAddr) {
        self.admin_throttle.succeeded(ip)
    }

    /// Cancel every in-flight request that belongs to one Team key.
    pub(crate) fn cancel_team_key(&self, key_id: &str) {
        if let Some(token) = self.team_cancels.lock().unwrap().remove(key_id) {
            token.cancel();
        }
    }

    fn team_cancel(&self, key_id: &str) -> CancellationToken {
        let mut cancels = self.team_cancels.lock().unwrap();
        cancels
            .entry(key_id.to_owned())
            .or_insert_with(CancellationToken::new)
            .clone()
    }
    fn save(&self, config: Config) -> Result<()> {
        write_private(
            &self.data.join("http-api.json"),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        *self.config.lock().unwrap() = config;
        Ok(())
    }
    pub fn status(&self) -> Result<Value> {
        let running = self
            .running
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| !r.task.is_finished());
        status_value(
            &self.config.lock().unwrap(),
            running,
            self.last_error.lock().unwrap().clone(),
            crate::api_autostart::enabled(&self.data)?,
        )
    }
    pub async fn restore(self: &Arc<Self>, service: &Arc<Service>) {
        let config = self.config.lock().unwrap().clone();
        if config.enabled || config.web_code.is_some() {
            if let Err(e) = self.start(service, config).await {
                *self.last_error.lock().unwrap() = Some(e.to_string());
                eprintln!("API 恢复失败：{e:#}");
            }
        }
    }
    fn start<'a>(
        self: &'a Arc<Self>,
        service: &'a Arc<Service>,
        config: Config,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            validate_address(&config.host, config.port)?;
            if config.web_code.is_some() && !web::available() {
                bail!("当前构建未包含网页资源")
            }
            if let Some(r) = self
                .running
                .lock()
                .unwrap()
                .as_ref()
                .filter(|r| !r.task.is_finished())
            {
                if r.host != config.host || r.port != config.port {
                    bail!("请先关闭网页服务和 API，再修改监听地址或端口")
                }
                return self.save(config);
            }
            let listener = TcpListener::bind((config.host.as_str(), config.port))
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "无法监听 API 地址和端口 {}:{}：{e}",
                        config.host,
                        config.port
                    )
                })?;
            self.save(config.clone())?;
            let cancel = service.stop.child_token();
            let weak = Arc::downgrade(service);
            let api = self.clone();
            let stop = cancel.clone();
            let task = tokio::spawn(async move {
                if let Err(e) = listen(listener, weak, api.clone(), stop).await {
                    *api.last_error.lock().unwrap() = Some(e.to_string());
                    eprintln!("API 监听失败：{e:#}");
                }
            });
            *self.running.lock().unwrap() = Some(Running {
                host: config.host,
                port: config.port,
                cancel,
                task,
            });
            *self.last_error.lock().unwrap() = None;
            Ok(())
        })
    }
    pub(crate) async fn reset(&self, keep_web: bool) -> Result<()> {
        let _gate = self.gate.lock().await;
        let old = self.config.lock().unwrap().clone();
        let config = if keep_web {
            Config { host: old.host, port: old.port, web_code: old.web_code, web_allow_anonymous: old.web_allow_anonymous, web_external_url: old.web_external_url, web_cancel: old.web_cancel, ..Config::default() }
        } else {
            Config::default()
        };
        self.save(config)?;
        old.api_cancel.cancel();
        for key in old.keys {
            key.cancel.cancel();
        }
        if !keep_web { self.shutdown().await?; }
        if crate::api_autostart::enabled(&self.data)? {
            let data = self.data.clone();
            tokio::task::spawn_blocking(move || {
                crate::api_autostart::configure(&data, &std::env::current_exe()?, false)
            })
            .await??;
        }
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<()> {
        let running = self.running.lock().unwrap().take();
        if let Some(r) = running {
            r.cancel.cancel();
            r.task.await.context("API 停止任务失败")?;
        }
        Ok(())
    }
    fn web_code(&self) -> Result<String> {
        let config = self.config.lock().unwrap();
        anyhow::ensure!(!config.web_allow_anonymous, "网页访问码已关闭");
        config.web_code.clone().context("请先启用网页服务")
    }
    // Callers hold the management lock so checking the session and changing the code are atomic.
    fn update_web_code(&self, required: bool, rotate: bool) -> Result<Option<String>> {
        let mut config = self.config.lock().unwrap().clone();
        let allow_anonymous = !required;
        if rotate {
            anyhow::ensure!(config.web_code.is_some(), "请先启用网页服务");
            anyhow::ensure!(!config.web_allow_anonymous, "网页访问码已关闭");
        } else if config.web_allow_anonymous == allow_anonymous {
            return Ok(if required { config.web_code } else { None });
        }
        config.web_allow_anonymous = allow_anonymous;
        if required && config.web_code.is_some() {
            config.web_code = Some(uuid::Uuid::new_v4().simple().to_string());
        }
        let code = if required { config.web_code.clone() } else { None };
        let cancel = std::mem::take(&mut config.web_cancel);
        self.save(config)?;
        cancel.cancel();
        Ok(code)
    }
    pub async fn manage(
        self: &Arc<Self>,
        action: ApiAction,
        service: &Arc<Service>,
    ) -> Result<Value> {
        let _gate = self.gate.lock().await;
        let web_action = matches!(action, ApiAction::WebStart { .. } | ApiAction::WebStop);
        match action {
            ApiAction::Status => self.status(),
            ApiAction::Start { host, port } | ApiAction::WebStart { host, port } => {
                let mut c = self.config.lock().unwrap().clone();
                c.host = host.unwrap_or(c.host);
                c.port = port.unwrap_or(c.port);
                if web_action {
                    c.web_code.get_or_insert_with(|| uuid::Uuid::new_v4().simple().to_string());
                } else {
                    c.enabled = true;
                }
                self.start(service, c).await?;
                self.status()
            }
            ApiAction::Stop | ApiAction::WebStop => {
                let mut c = self.config.lock().unwrap().clone();
                let cancel = if web_action {
                    c.web_code = None;
                    std::mem::take(&mut c.web_cancel)
                } else {
                    c.enabled = false;
                    std::mem::take(&mut c.api_cancel)
                };
                let idle = !c.enabled && c.web_code.is_none();
                self.save(c)?;
                cancel.cancel();
                if idle { self.shutdown().await?; }
                *self.last_error.lock().unwrap() = None;
                self.status()
            }
            ApiAction::WebCode => Ok(json!({"code":self.web_code()?})),
            ApiAction::WebRotateCode => {
                self.update_web_code(true, true)?;
                self.status()
            }
            ApiAction::WebSetAccessCode { required } => {
                self.update_web_code(required, false)?;
                self.status()
            }
            ApiAction::WebSetExternalUrl { url } => {
                let url = url.as_deref().map(web::external_origin).transpose()?;
                let mut config = self.config.lock().unwrap().clone();
                config.web_external_url = url;
                self.save(config)?;
                self.status()
            }
            ApiAction::Configure { host, port } => {
                validate_address(&host, port)?;
                if self
                    .running
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|r| !r.task.is_finished())
                {
                    bail!("请先关闭网页服务和 API，再修改监听地址或端口")
                }
                let mut c = self.config.lock().unwrap().clone();
                c.host = host;
                c.port = port;
                self.save(c)?;
                self.status()
            }
            ApiAction::ListKeys => Ok(Value::Array(
                self.config
                    .lock()
                    .unwrap()
                    .keys
                    .iter()
                    .map(key_metadata)
                    .collect(),
            )),
            ApiAction::CopyKey { id } => {
                let config = self.config.lock().unwrap();
                let secret = match id {
                    Some(id) => config.keys.iter().find(|key| key.id == id)
                        .context("API Key 不存在")?.secret.as_ref(),
                    None => config.keys.iter().rev().find_map(|key| key.secret.as_ref()),
                }.context("请先创建 API Key")?;
                Ok(json!({"key":secret}))
            }
            ApiAction::CreateKey { name } => self.create_key(name, KeyScope::All),
            ApiAction::CreateScopedKey { name, paths } => {
                let scope = KeyScope::create(&service.store, sag_protocol::ApiScope::Folders { paths })?;
                self.create_key(name, scope)
            }
            ApiAction::UpdateKeyScope { id, scope } => {
                let scope = KeyScope::create(&service.store, scope)?;
                let mut c = self.config.lock().unwrap().clone();
                let key = c.keys.iter_mut().find(|key| key.id == id).context("API Key 不存在")?;
                key.scope = scope;
                let old = std::mem::take(&mut key.cancel);
                let result = key_metadata(key);
                self.save(c)?;
                old.cancel();
                Ok(result)
            }
            ApiAction::RevokeKey { id } => {
                let mut c = self.config.lock().unwrap().clone();
                let key = c
                    .keys
                    .iter()
                    .find(|k| k.id == id)
                    .context("API Key 不存在")?
                    .clone();
                c.keys.retain(|k| k.id != id);
                self.save(c)?;
                key.cancel.cancel();
                Ok(json!({"revoked":id}))
            }
            ApiAction::Autostart { enabled } => {
                let data = self.data.clone();
                let result = tokio::task::spawn_blocking(move || match enabled {
                    Some(value) => {
                        crate::api_autostart::configure(&data, &std::env::current_exe()?, value)
                    }
                    None => crate::api_autostart::enabled(&data),
                })
                .await??;
                Ok(json!({"enabled":result}))
            }
        }
    }
    fn create_key(&self, name: String, scope: KeyScope) -> Result<Value> {
        if name.trim().is_empty() || name.chars().count() > 100 {
            bail!("Key 名称需为 1–100 个字符")
        }
        let secret = format!(
            "sag_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let key = Key {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.trim().into(),
            prefix: format!("{}…{}", &secret[..12], &secret[secret.len() - 4..]),
            created_at: store::now(),
            digest: Sha256::digest(secret.as_bytes()).to_vec(),
            scope,
            secret: Some(secret.clone()),
            cancel: CancellationToken::new(),
        };
        let mut result = key_metadata(&key);
        result["key"] = json!(secret);
        let mut c = self.config.lock().unwrap().clone();
        c.keys.push(key);
        self.save(c)?;
        Ok(result)
    }
    fn authenticate(&self, request: &Request<Incoming>) -> Option<Authenticated> {
        let header = request
            .headers()
            .get(hyper::header::AUTHORIZATION)?
            .to_str()
            .ok()?;
        let (scheme, secret) = header.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Bearer") || secret.is_empty() {
            return None;
        }
        let digest = Sha256::digest(secret.as_bytes());
        let (enabled, api_cancel, legacy) = {
            let c = self.config.lock().unwrap();
            (
                c.enabled,
                c.api_cancel.clone(),
                c.keys
                    .iter()
                    .find(|k| bool::from(k.digest.ct_eq(digest.as_slice())))
                    .map(|k| (k.scope.clone(), k.cancel.clone())),
            )
        };
        if !enabled { return None; }
        // A Team key is bound to one Team directory and carries an explicit
        // permission set; a legacy key stays read-only over the whole library.
        if let Ok(Some(session)) = self.teams.authenticate(secret) {
            let scope = KeyScope::team(&session.root).ok()?;
            let key_cancel = self.team_cancel(&session.key_id);
            return Some(Authenticated {
                scope,
                team: Some(access::TeamAccess {
                    team_id: session.team_id,
                    team_name: session.team_name,
                    root: session.root,
                    key_id: session.key_id,
                    key_name: session.key_name,
                    permissions: session.permissions,
                }),
                key_cancel,
                api_cancel,
            });
        }
        legacy.map(|(scope, key_cancel)| Authenticated {
            scope,
            team: None,
            key_cancel,
            api_cancel,
        })
    }
}
fn key_metadata(k: &Key) -> Value {
    json!({"id":k.id,"name":k.name,"prefix":k.prefix,"created_at":k.created_at,"copyable":k.secret.is_some(),"scope":k.scope.public()})
}
fn validate_address(host: &str, port: u16) -> Result<()> {
    let _: IpAddr = host.parse().context("请输入有效的监听 IP 地址")?;
    if port == 0 {
        bail!("端口范围为 1–65535")
    }
    Ok(())
}

type HttpResponse = Response<BoxBody<Bytes, std::convert::Infallible>>;
fn response(status: StatusCode, value: Value) -> HttpResponse {
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(serde_json::to_vec(&value).unwrap())).boxed())
        .unwrap()
}
#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}
impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl ToString) -> Self {
        Self {
            status,
            code,
            message: message.to_string(),
        }
    }
    fn internal(e: impl ToString) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", e)
    }
    fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "未授权")
    }
    fn stopped() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "api_stopped", "API 已关闭")
    }
    fn bad(e: impl ToString) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", e)
    }
    fn response(self, id: &str) -> HttpResponse {
        response(
            self.status,
            json!({"request_id":id,"error":{"code":self.code,"message":self.message}}),
        )
    }
}
async fn listen(
    listener: TcpListener,
    service: Weak<Service>,
    api: Arc<ApiService>,
    stop: CancellationToken,
) -> Result<()> {
    let connections = Arc::new(Semaphore::new(64));
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _=stop.cancelled()=>break,
            accepted=listener.accept()=>{
                let (stream,_)=accepted?;
                let Ok(permit)=connections.clone().try_acquire_owned() else {continue};
                let local=stream.local_addr()?;
                let service=service.clone();let api=api.clone();let stop=stop.clone();
                jobs.spawn(async move {
                    let _permit=permit;
                    let disconnected=CancellationToken::new();let _guard=disconnected.clone().drop_guard();
                    let disconnect=disconnected.clone();let shutdown=stop.clone();
                    let handler=hyper::service::service_fn(move|request|{
                        let service=service.clone();let api=api.clone();let stop=stop.clone();let disconnected=disconnected.clone();
                        async move {Ok::<_,std::convert::Infallible>(handle_http(request,service,api,stop,disconnected,local).await)}
                    });
                    let mut builder=hyper::server::conn::http1::Builder::new();
                    builder.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(10));
                    let connection=builder.serve_connection(TokioIo::new(stream),handler);tokio::pin!(connection);
                    let result=tokio::select! {
                        result=&mut connection=>result,
                        _=shutdown.cancelled()=>{connection.as_mut().graceful_shutdown();connection.await},
                    };
                    disconnect.cancel();
                    if let Err(e)=result {if !e.is_incomplete_message()&&!e.is_closed(){eprintln!("API HTTP 连接结束：{e}")}}
                });
            },
            result=jobs.join_next(),if !jobs.is_empty()=>{result.unwrap().context("API 连接任务失败")?;},
        }
    }
    drop(listener);
    while let Some(result) = jobs.join_next().await {
        result.context("API 连接停止失败")?;
    }
    Ok(())
}
async fn handle_http(
    mut request: Request<Incoming>,
    service: Weak<Service>,
    api: Arc<ApiService>,
    stop: CancellationToken,
    disconnected: CancellationToken,
    local: SocketAddr,
) -> HttpResponse {
    let started = Instant::now();
    let id = uuid::Uuid::new_v4().to_string();
    if admin::owns(request.uri().path()) {
        return admin::handle(request, service.upgrade(), &api, local, &id).await;
    }
    if web::owns(request.uri().path()) {
        return web::handle(request, service, &api, stop, disconnected, local, &id).await;
    }
    let is_mcp = request.uri().path() == "/mcp";
    let Some(authenticated) = api.authenticate(&request) else {
        let mut response = ApiError::unauthorized().response(&id);
        if is_mcp {
            response.headers_mut().insert(hyper::header::WWW_AUTHENTICATE, hyper::header::HeaderValue::from_static("Bearer"));
        }
        return response;
    };
    let Some(service) = service.upgrade() else {
        return ApiError::stopped().response(&id);
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let key_cancel = authenticated.key_cancel.clone();
    let api_cancel = authenticated.api_cancel.clone();
    let operation = async {
        if is_mcp {
            request.headers_mut().remove(hyper::header::AUTHORIZATION);
            mcp::handle(request, service, authenticated, cancel.clone(), started, &id, local).await
        } else {
            dispatch(request, service, authenticated, cancel.clone(), started, &id).await.map(|value| response(StatusCode::OK, value))
        }
    };
    let result = tokio::select! {
        biased;
        _=key_cancel.cancelled()=>Err(ApiError::unauthorized()),
        _=api_cancel.cancelled()=>Err(ApiError::stopped()),
        _=stop.cancelled()=>Err(ApiError::stopped()),
        _=disconnected.cancelled()=>Err(ApiError::new(StatusCode::REQUEST_TIMEOUT,"request_cancelled","调用方已断开")),
        result=operation=>result,
    };
    match result {
        Ok(response) => response,
        Err(e) => e.response(&id),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchRequest {
    query: String,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default = "deep")]
    mode: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default = "limit")]
    limit: usize,
}
fn deep() -> String {
    "deep".into()
}
fn limit() -> usize {
    10
}
async fn dispatch(
    request: Request<Incoming>,
    service: Arc<Service>,
    authenticated: Authenticated,
    cancel: CancellationToken,
    started: Instant,
    id: &str,
) -> std::result::Result<Value, ApiError> {
    let path = request.uri().path();
    // Team ingestion routes have their own method rules.
    if path.starts_with("/v1/files")
        || path.starts_with("/v1/links")
        || path.starts_with("/v1/ingest/")
        || path.starts_with("/v1/documents")
    {
        return teams::dispatch(request, service, authenticated, started).await;
    }
    let access = authenticated.scope.clone();
    let expected = match path {
        "/v1/search" => hyper::Method::POST,
        "/v1/folders" | "/v1/status" => hyper::Method::GET,
        _ => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "接口不存在",
            ))
        }
    };
    if request.method() != expected {
        return Err(ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "HTTP 方法不受支持",
        ));
    }
    match path {
        "/v1/status" => {
            authenticated.require_read()?;
            let c = service.api.config.lock().unwrap().clone();
            let store = service.store.clone();
            let roots = tokio::task::spawn_blocking(move || access.status_roots(&store))
                .await.map_err(ApiError::internal)??;
            let mut value = json!({"version":sag_protocol::BUILD_VERSION,"api":{"enabled":c.enabled,"running":true},"decision_configured":service.cli.status().map_err(ApiError::internal)?.jev_configured,"roots":roots});
            if let Some(team) = &authenticated.team {
                value["team"] = json!({
                    "id": team.team_id,
                    "name": team.team_name,
                    "root": team.root.to_string_lossy(),
                    "key_id": team.key_id,
                    "key_name": team.key_name,
                    "permissions": {
                        "read": team.permissions.can_read(),
                        "write": team.permissions.can_write(),
                        "delete": team.permissions.can_delete(),
                    },
                    "document_count": crate::teams::document_count(&service.store, &team.root),
                });
            }
            Ok(value)
        }
        "/v1/folders" => {
            authenticated.require_read()?;
            let url = reqwest::Url::parse(&format!("http://localhost{}", request.uri()))
                .map_err(ApiError::bad)?;
            let mut path = None;
            for (key, value) in url.query_pairs() {
                if key != "path" || path.is_some() {
                    return Err(ApiError::bad("仅支持一个 path 查询参数"));
                }
                path = Some(value.into_owned());
            }
            let store = service.store.clone();
            tokio::task::spawn_blocking(move || folders(&store, path.as_deref(), &access))
                .await
                .map_err(ApiError::internal)?
        }
        "/v1/search" => {
            authenticated.require_read()?;
            let content_type = request
                .headers()
                .get(hyper::header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("");
            if !content_type
                .split(';')
                .next()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
            {
                return Err(ApiError::bad("Content-Type 必须为 application/json"));
            }
            let collected = tokio::time::timeout_at(
                started + Duration::from_secs(30),
                Limited::new(request.into_body(), sag_protocol::MAX_REQUEST as usize).collect(),
            )
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::REQUEST_TIMEOUT,
                    "invalid_request",
                    "请求体接收超时",
                )
            })?;
            let bytes = collected
                .map_err(|e| {
                    if e.is::<http_body_util::LengthLimitError>() {
                        ApiError::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "request_too_large",
                            "请求体过大",
                        )
                    } else {
                        ApiError::bad(e)
                    }
                })?
                .to_bytes();
            let input: SearchRequest = serde_json::from_slice(&bytes).map_err(ApiError::bad)?;
            run_search(service, input, access, cancel, started, id.to_owned()).await
        }
        _ => unreachable!(),
    }
}
async fn run_search(
    service: Arc<Service>,
    input: SearchRequest,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
    id: String,
) -> std::result::Result<Value, ApiError> {
    if input.query.trim().is_empty()
        || input.query.chars().count() > 2000
        || !(1..=100).contains(&input.limit)
        || !matches!(input.mode.as_str(), "deep" | "fast")
    {
        return Err(ApiError::bad("query 需为 1–2000 个字符，mode 为 deep 或 fast，limit 范围 1–100"));
    }
    let deadline = started + Duration::from_secs(if input.mode == "fast" { 30 } else { 60 });
    let operation = async {
        let permit = tokio::select! {_=cancel.cancelled()=>return Err(ApiError::stopped()),permit=service.requests.clone().acquire_owned()=>permit.map_err(ApiError::internal)?};
        let work = tokio::spawn(async move {
            let _permit = permit;
            search(service, input, access, cancel, started, id).await
        });
        work.await.map_err(ApiError::internal)?
    };
    tokio::time::timeout_at(deadline, operation).await.map_err(|_| {
        ApiError::new(StatusCode::GATEWAY_TIMEOUT, "search_timeout", "搜索请求超时")
    })?
}
fn directory(store: &Store, value: &str) -> std::result::Result<PathBuf, ApiError> {
    let path = Path::new(value);
    if !path.is_absolute() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "请使用完整目录路径",
        ));
    }
    let canonical = path.canonicalize().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::new(StatusCode::NOT_FOUND, "directory_not_found", "目录不存在")
        } else {
            ApiError::bad(e)
        }
    })?;
    if !canonical.is_dir() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "路径必须为目录",
        ));
    }
    store.indexed_path(&canonical).map_err(|_| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "path_not_allowed",
            "目录不在允许的知识库范围内",
        )
    })
}
fn scopes(store: &Store, paths: &[String]) -> std::result::Result<Vec<String>, ApiError> {
    let mut paths = if paths.is_empty() {
        store
            .roots()
            .map_err(ApiError::internal)?
            .into_iter()
            .map(|r| directory(store, &r.path))
            .collect::<std::result::Result<Vec<_>, _>>()?
    } else {
        paths
            .iter()
            .map(|p| directory(store, p))
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    paths.sort();
    paths.dedup();
    let mut selected: Vec<PathBuf> = vec![];
    for path in paths {
        if !selected.iter().any(|p| path.starts_with(p)) {
            selected.push(path)
        }
    }
    selected
        .iter()
        .map(|p| store::path_text(p).map_err(ApiError::internal))
        .collect()
}
fn folders(store: &Store, path: Option<&str>, access: &KeyScope) -> std::result::Result<Value, ApiError> {
    let granted = access.validate(store)?;
    if let Some(path) = path { access.resolve(store, &[path.to_owned()])?; }
    else if let Some(paths) = granted {
        return Ok(json!({"folders":paths.iter().map(|path| json!({
            "name":Path::new(path).file_name().unwrap_or_default().to_string_lossy(),"path":path
        })).collect::<Vec<_>>()}));
    }
    let values = if let Some(path) = path {
        let path = directory(store, path)?;
        let settings = store.settings().map_err(ApiError::internal)?;
        let root = store
            .roots()
            .map_err(ApiError::internal)?
            .into_iter()
            .find(|r| path.starts_with(&r.path))
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::FORBIDDEN,
                    "path_not_allowed",
                    "目录已从知识库移除",
                )
            })?;
        let mut rules = crate::ignore_rules::matcher(Path::new(&root.path));
        let mut values = vec![];
        for entry in store
            .entries(&path, settings.show_hidden)
            .map_err(ApiError::internal)?
        {
            let indexed_path = path.join(&entry.name);
            if entry.directory
                && !store.is_excluded(&indexed_path).map_err(ApiError::internal)?
                && !crate::ignore_rules::is_ignored(&mut rules, &indexed_path, true)
                    .map_err(ApiError::internal)?
            {
                values.push(json!({"name":entry.name,"path":entry.path}))
            }
        }
        values
    } else {
        store
            .roots()
            .map_err(ApiError::internal)?
            .into_iter()
            .map(|r| json!({"name":r.name,"path":r.path}))
            .collect()
    };
    Ok(json!({"folders":values}))
}
async fn search(
    service: Arc<Service>,
    input: SearchRequest,
    access: KeyScope,
    cancel: CancellationToken,
    started: Instant,
    id: String,
) -> std::result::Result<Value, ApiError> {
    let store = service.store.clone();
    let paths = input.paths.clone();
    let exclude = input.exclude.clone();
    let selection = access.clone();
    let (scope, files_only) = tokio::task::spawn_blocking(move || {
        selection.search_scope(&store, &paths, &exclude)
    })
        .await
        .map_err(ApiError::internal)??;
    let canonical_scope = scope.iter().map(|path| Path::new(path).canonicalize())
        .collect::<std::io::Result<Vec<_>>>().map_err(ApiError::internal)?;
    let settings = service.store.settings().map_err(ApiError::internal)?;
    if input.mode == "deep"
        && !service
            .cli
            .status()
            .map_err(ApiError::internal)?
            .jev_configured
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "decision_not_configured",
            "请先配置决策模型",
        ));
    }
    let candidates = if scope.is_empty() {
        vec![]
    } else if input.mode == "fast" {
        let store = service.store.clone();
        let query = input.query.clone();
        let scope = scope.clone();
        let limit = input.limit;
        tokio::task::spawn_blocking(move || {
            let expression = crate::text::match_query(&query);
            if expression.is_empty() {
                Ok(vec![])
            } else {
                let scope = if files_only { store::SearchScope::Files(&scope) } else { store::SearchScope::Paths(&scope) };
                store.candidate_query_in_scope(&expression, None, scope, &[], &[], limit)
            }
        })
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?
    } else {
        let tools = SagTools {
            store: service.store.clone(),
            http: service.model_http(),
            data_dir: service.data_dir.clone(),
            settings,
            scope: scope.clone(),
            references: vec![],
            enabled: vec!["search".into()],
            cancel: cancel.clone(),
            progress: Arc::new(|_, _| {}),
        };
        let operation = async {
            let arguments = json!({"query":input.query.trim(),"top_k":input.limit});
            if files_only { tools.execute_with_file_scope("search", arguments).await }
            else { tools.execute("search", arguments).await }
        };
        tokio::select! {_=cancel.cancelled()=>return Err(ApiError::stopped()),result=operation=>result.map_err(|e| {
            if e.downcast_ref::<crate::models::DecisionRequestError>().is_some() {
                ApiError::new(StatusCode::BAD_GATEWAY,"decision_request_failed",e)
            } else { ApiError::internal(e) }
        })?.sources}
    };
    if cancel.is_cancelled() {
        return Err(ApiError::stopped());
    }
    let store = service.store.clone();
    let token = cancel.clone();
    let (results,truncated)=tokio::task::spawn_blocking(move||{
        access.validate(&store)?;
        let mut groups=indexmap::IndexMap::<(String,String),(String,Vec<(usize,usize)>)>::new();
        for candidate in candidates {
            let (_,ranges)=groups.entry((candidate.path,candidate.heading)).or_insert_with(||(candidate.hash,vec![]));
            ranges.extend(candidate.source_spans.iter().map(|span|(span.start_byte,span.end_byte)));
        }
        let mut results=vec![];let mut bytes=0;
        for ((path,heading),(hash,mut ranges)) in groups {
            if token.is_cancelled(){return Err(ApiError::stopped())}
            let document=store.document(Path::new(&path)).map_err(ApiError::internal)?;
            if document.hash!=hash{return Err(ApiError::internal("文件已修改，请重新搜索"))}
            let canonical=store.authorize(Path::new(&path)).map_err(ApiError::internal)?;
            let source=document.source_path.as_deref().map(|path| store.authorize(Path::new(path))).transpose().map_err(ApiError::internal)?;
            access.check_document(&store, source.as_deref().unwrap_or(&canonical))?;
            if !canonical_scope.iter().any(|s|if files_only {canonical==*s}else{canonical.starts_with(s)||source.as_ref().is_some_and(|path| path.starts_with(s))}){return Err(ApiError::internal("结果超出搜索范围"))}
            ranges.sort_unstable();let mut merged:Vec<(usize,usize)>=vec![];
            for (start,end) in ranges{if let Some(last)=merged.last_mut().filter(|last|start<=last.1){last.1=last.1.max(end)}else{merged.push((start,end))}}
            let lines=crate::text::Lines::new(&document.body);
            for (start,end) in merged {
                let span=lines.span(&document.body,start,end);
                let result=json!({"path":document.path,"heading":heading,"start_line":span.start_line,"end_line":span.end_line,"content":document.body[span.start_byte..span.end_byte]});
                bytes+=serde_json::to_vec(&result).map_err(ApiError::internal)?.len()+1;
                if bytes>sag_protocol::MAX_RESPONSE as usize-1024{return Ok((results,true))}
                results.push(result);
                if results.len()==input.limit{return Ok((results,false))}
            }
        }
        Ok((results,false))
    }).await.map_err(ApiError::internal)??;
    let output = json!({"request_id":id,"mode":input.mode,"elapsed_ms":started.elapsed().as_millis() as u64,"results":results,"truncated":truncated});
    Ok(output)
}

#[cfg(test)]
mod tests;
