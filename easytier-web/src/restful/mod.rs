mod auth;
pub(crate) mod captcha;
mod central_network;
mod device_access_tokens;
mod device_rebind_requests;
mod management_connection_events;
mod network;
pub(crate) mod observability;
pub(crate) mod oidc;
mod rpc;
#[cfg(test)]
pub(crate) use rpc::{ProxyRpcRequest, handle_proxy_rpc_by_session};
mod server_logs;
mod server_resources;
mod users;

use std::{net::SocketAddr, sync::Arc};

use axum::extract::Path;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self as axum_mw, Next};
use axum::response::Response;
use axum::routing::{delete, post};
use axum::{Extension, Json, Router, extract::State, routing::get};
use axum_login::tower_sessions::{ExpiredDeletion, SessionManagerLayer};
use axum_login::{AuthManagerLayerBuilder, AuthUser, login_required};
use easytier::common::config::{ConfigLoader, NetworkConfig, NetworkConfigExt, TomlConfigLoader};
use easytier::proto::rpc_types;
use network::NetworkApi;
use sea_orm::DbErr;
use tokio::net::TcpListener;
use tokio_util::task::AbortOnDropHandle;
use tower_sessions::Expiry;
use tower_sessions::cookie::time::Duration;
use tower_sessions::cookie::{Key, SameSite};
use tower_sessions_sqlx_store::SqliteStore;
use users::{AuthSession, Backend};

use crate::FeatureFlags;
use crate::central_network::service::CentralNetworkService;
use crate::client_manager::ClientManager;
use crate::client_manager::storage::StorageToken;
use crate::db::{Db, UserIdInDb};
use crate::webhook::SharedWebhookConfig;

/// Embed assets for web dashboard, build frontend first
#[cfg(feature = "embed")]
#[derive(rust_embed::RustEmbed, Clone)]
#[folder = "frontend/dist/"]
struct Assets;

pub struct RestfulServer {
    bind_addr: SocketAddr,
    client_mgr: Arc<ClientManager>,
    central_service: Arc<CentralNetworkService>,
    feature_flags: Arc<FeatureFlags>,
    webhook_config: SharedWebhookConfig,
    config_server_protocol: String,
    config_server_protocols: Vec<String>,
    config_server_port: u16,
    config_server_host: Option<String>,
    advertised_config_server_urls: Vec<String>,
    config_server_public_key: Option<String>,
    observability: Arc<observability::Observability>,
    server_logs: Arc<crate::server_logs::ServerLogs>,
    db: Db,
    oidc_config: oidc::OidcConfig,
    web_router: Option<Router>,
}

type AppStateInner = Arc<ClientManager>;
type AppState = State<AppStateInner>;

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ListSessionJsonResp(Vec<StorageToken>);

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct GetSummaryJsonResp {
    device_count: u32,
}

#[derive(Clone)]
struct ConsoleInfoConfig {
    config_server_protocol: String,
    config_server_protocols: Vec<String>,
    config_server_port: u16,
    config_server_host: Option<String>,
    webhook_auth: bool,
    advertised_config_server_url: Option<String>,
    advertised_config_server_urls: Vec<String>,
    config_server_public_key: Option<String>,
    registration_enabled: bool,
}

#[derive(serde::Serialize)]
struct GetConsoleInfoJsonResp {
    username: String,
    server_logs_access: bool,
    config_server_protocol: String,
    config_server_protocols: Vec<String>,
    config_server_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_server_host: Option<String>,
    webhook_auth: bool,
    advertised_config_server_url: Option<String>,
    advertised_config_server_urls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_server_public_key: Option<String>,
    registration_enabled: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct GenerateConfigRequest {
    config: NetworkConfig,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct GenerateConfigResponse {
    error: Option<String>,
    toml_config: Option<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ParseConfigRequest {
    toml_config: String,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct ParseConfigResponse {
    error: Option<String>,
    config: Option<NetworkConfig>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct Error {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_config_revision: Option<String>,
}
type RpcError = rpc_types::error::Error;
type HttpHandleError = (StatusCode, Json<Error>);

pub fn other_error<T: ToString>(error_message: T) -> Error {
    Error {
        message: error_message.to_string(),
        code: None,
        current_config_revision: None,
    }
}

async fn authed_user_id(auth_session: &AuthSession) -> Result<UserIdInDb, HttpHandleError> {
    auth_session
        .user()
        .await
        .as_ref()
        .map(|user| user.id())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(other_error("No user id found")),
            )
        })
}

pub fn convert_db_error(e: DbErr) -> HttpHandleError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        other_error(format!("DB Error: {:#}", e)).into(),
    )
}

impl RestfulServer {
    async fn handle_auth_config(
        Extension(flags): Extension<Arc<FeatureFlags>>,
        Extension(oidc): Extension<oidc::OidcConfig>,
    ) -> Json<serde_json::Value> {
        Json(
            serde_json::json!({"registration_enabled": !flags.disable_registration,"oidc_enabled": oidc.enabled}),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        bind_addr: SocketAddr,
        client_mgr: Arc<ClientManager>,
        central_service: Arc<CentralNetworkService>,
        db: Db,
        web_router: Option<Router>,
        feature_flags: Arc<FeatureFlags>,
        oidc_config: oidc::OidcConfig,
        webhook_config: SharedWebhookConfig,
        config_server_protocol: String,
        config_server_protocols: Vec<String>,
        config_server_port: u16,
        config_server_host: Option<String>,
        advertised_config_server_urls: Vec<String>,
        config_server_public_key: Option<String>,
        observability: Arc<observability::Observability>,
        server_logs: Arc<crate::server_logs::ServerLogs>,
    ) -> anyhow::Result<Self> {
        assert!(client_mgr.is_running());

        Ok(RestfulServer {
            bind_addr,
            client_mgr,
            central_service,
            feature_flags,
            webhook_config,
            config_server_protocol,
            config_server_protocols,
            config_server_port,
            config_server_host,
            advertised_config_server_urls,
            config_server_public_key,
            observability,
            server_logs,
            db,
            oidc_config,
            web_router,
        })
    }

    async fn handle_list_all_sessions(
        auth_session: AuthSession,
        State(client_mgr): AppState,
    ) -> Result<Json<ListSessionJsonResp>, HttpHandleError> {
        let Some(user) = auth_session.user().await else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };
        let ret = client_mgr.list_sessions_by_user_id(user.id()).await;
        Ok(ListSessionJsonResp(ret).into())
    }

    async fn handle_get_summary(
        auth_session: AuthSession,
        State(client_mgr): AppState,
        Extension(config): Extension<ConsoleInfoConfig>,
        Extension(service): Extension<Arc<CentralNetworkService>>,
    ) -> Result<Json<GetSummaryJsonResp>, HttpHandleError> {
        let Some(user) = auth_session.user().await else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        let device_count = if config.webhook_auth {
            client_mgr.list_machine_by_user_id(user.id()).await.len()
        } else {
            service
                .db
                .list_devices(user.id())
                .await
                .map_err(convert_db_error)?
                .len()
        };

        Ok(GetSummaryJsonResp {
            device_count: device_count as u32,
        }
        .into())
    }

    async fn handle_get_console_info(
        auth_session: AuthSession,
        Extension(config): Extension<ConsoleInfoConfig>,
        Extension(service): Extension<Arc<CentralNetworkService>>,
    ) -> Result<Json<GetConsoleInfoJsonResp>, HttpHandleError> {
        let Some(user) = auth_session.user().await else {
            return Err((StatusCode::UNAUTHORIZED, other_error("No such user").into()));
        };

        let server_logs_access = server_resources::is_admin(&service.db, user.id()).await?;
        Ok(GetConsoleInfoJsonResp {
            server_logs_access,
            username: user.db_user.username,
            config_server_protocol: config.config_server_protocol,
            config_server_protocols: config.config_server_protocols,
            config_server_port: config.config_server_port,
            config_server_host: config.config_server_host,
            webhook_auth: config.webhook_auth,
            advertised_config_server_url: config.advertised_config_server_url,
            advertised_config_server_urls: config.advertised_config_server_urls,
            config_server_public_key: config.config_server_public_key,
            registration_enabled: config.registration_enabled,
        }
        .into())
    }

    async fn handle_generate_config(
        Json(req): Json<GenerateConfigRequest>,
    ) -> Result<Json<GenerateConfigResponse>, HttpHandleError> {
        let config = req.config.gen_config();
        match config {
            Ok(c) => Ok(GenerateConfigResponse {
                error: None,
                toml_config: Some(c.dump()),
            }
            .into()),
            Err(e) => Ok(GenerateConfigResponse {
                error: Some(format!("{:?}", e)),
                toml_config: None,
            }
            .into()),
        }
    }

    async fn handle_parse_config(
        Json(req): Json<ParseConfigRequest>,
    ) -> Result<Json<ParseConfigResponse>, HttpHandleError> {
        let config = TomlConfigLoader::new_from_str(&req.toml_config)
            .and_then(|config| NetworkConfig::new_from_config(&config));
        match config {
            Ok(c) => Ok(ParseConfigResponse {
                error: None,
                config: Some(c),
            }
            .into()),
            Err(e) => Ok(ParseConfigResponse {
                error: Some(format!("{:?}", e)),
                config: None,
            }
            .into()),
        }
    }

    #[allow(unused_mut)]
    pub async fn start(
        mut self,
    ) -> Result<
        (
            AbortOnDropHandle<()>,
            AbortOnDropHandle<tower_sessions::session_store::Result<()>>,
        ),
        anyhow::Error,
    > {
        let listener = TcpListener::bind(self.bind_addr).await?;

        // Session layer.
        //
        // This uses `tower-sessions` to establish a layer that will provide the session
        // as a request extension.
        let session_store = SqliteStore::new(self.db.inner());
        session_store.migrate().await?;

        let delete_task = AbortOnDropHandle::new(tokio::task::spawn(
            session_store
                .clone()
                .continuously_delete_expired(tokio::time::Duration::from_secs(60)),
        ));

        // Generate a cryptographic key to sign the session cookie.
        let key = Key::generate();

        let session_layer = SessionManagerLayer::new(session_store)
            .with_secure(false)
            .with_same_site(SameSite::Lax)
            .with_expiry(Expiry::OnInactivity(Duration::days(1)))
            .with_signed(key);

        // Auth service.
        //
        // This combines the session layer with our backend to establish the auth
        // service which will provide the auth session as a request extension.
        let backend = Backend::new(self.db.clone());
        let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();
        let compression_layer = tower_http::compression::CompressionLayer::new()
            .br(true)
            .deflate(true)
            .gzip(true)
            .zstd(true)
            .quality(tower_http::compression::CompressionLevel::Default);

        // Token-authenticated management routes that bypass session auth.
        let internal_app = if self.webhook_config.has_internal_auth() {
            let internal_token = self
                .webhook_config
                .internal_auth_token
                .clone()
                .unwrap_or_default()
                .trim()
                .to_owned();
            let internal_routes = Router::new()
                .route(
                    "/api/internal/sessions",
                    get(Self::handle_list_all_sessions_internal),
                )
                .route(
                    "/api/internal/users/{user-id}/sessions/{machine-id}",
                    delete(Self::handle_disconnect_session_internal),
                )
                .merge(NetworkApi::build_route_internal())
                .merge(rpc::router_internal())
                .with_state(self.client_mgr.clone())
                .layer(axum_mw::from_fn(move |req, next| {
                    let token = internal_token.clone();
                    internal_auth_middleware(token, req, next)
                }));
            Some(internal_routes)
        } else {
            None
        };

        let central_routes = if self.webhook_config.has_external_endpoint() {
            Router::new()
        } else {
            central_network::CentralNetworkApi::build_route()
        };
        let mut app = Router::new()
            .route("/api/v1/summary", get(Self::handle_get_summary))
            .route("/api/v1/console-info", get(Self::handle_get_console_info))
            .route("/api/v1/sessions", get(Self::handle_list_all_sessions))
            .merge(central_routes)
            .merge(NetworkApi::build_route())
            .merge(rpc::router())
            .merge(device_access_tokens::router())
            .merge(device_rebind_requests::router())
            .merge(management_connection_events::router())
            .merge(observability::router())
            .merge(server_resources::router())
            .merge(server_logs::router())
            .route_layer(login_required!(Backend))
            .merge(auth::router().layer(Extension(self.feature_flags.clone())))
            .merge(oidc::router())
            .route("/auth/config", get(Self::handle_auth_config))
            .with_state(self.client_mgr.clone())
            .route(
                "/api/v1/generate-config",
                post(Self::handle_generate_config),
            )
            .route("/api/v1/parse-config", post(Self::handle_parse_config))
            .layer(Extension(self.central_service.clone()))
            .layer(Extension(self.observability.clone()))
            .layer(Extension(self.server_logs.clone()))
            .layer(Extension(self.oidc_config.clone()))
            .layer(Extension(ConsoleInfoConfig {
                config_server_protocol: self.config_server_protocol.clone(),
                config_server_protocols: self.config_server_protocols.clone(),
                config_server_port: self.config_server_port,
                config_server_host: self
                    .advertised_config_server_urls
                    .first()
                    .and_then(|value| url::Url::parse(value).ok())
                    .and_then(|url| url.host_str().map(str::to_owned))
                    .or_else(|| self.config_server_host.clone()),
                webhook_auth: self.webhook_config.has_external_endpoint(),
                advertised_config_server_url: self.advertised_config_server_urls.first().cloned(),
                advertised_config_server_urls: self.advertised_config_server_urls,
                config_server_public_key: self.config_server_public_key,
                registration_enabled: !self.feature_flags.disable_registration,
            }))
            .layer(Extension(self.feature_flags.clone()))
            .layer(auth_layer)
            .layer(axum_mw::from_fn(secure_cookie_on_https_middleware))
            .layer(build_cors_layer(self.oidc_config.frontend_base_url.as_deref()))
            .layer(compression_layer);

        if let Some(internal_routes) = internal_app {
            app = app.merge(internal_routes);
        }
        app = app.merge(observability::collector_router(
            self.client_mgr.clone(),
            self.observability.clone(),
            self.central_service.clone(),
        ));

        #[cfg(feature = "embed")]
        let app = if let Some(web_router) = self.web_router.take() {
            app.merge(web_router)
        } else {
            app
        };

        let serve_task = AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));

        Ok((serve_task, delete_task))
    }

    /// Session listing endpoint for token-authenticated management clients.
    async fn handle_list_all_sessions_internal(
        State(client_mgr): AppState,
    ) -> Result<Json<ListSessionJsonResp>, HttpHandleError> {
        let ret = client_mgr.list_all_sessions().await;
        Ok(ListSessionJsonResp(ret).into())
    }

    async fn handle_disconnect_session_internal(
        Path((user_id, machine_id)): Path<(UserIdInDb, uuid::Uuid)>,
        State(client_mgr): AppState,
    ) -> Result<StatusCode, HttpHandleError> {
        if client_mgr
            .disconnect_session_by_machine_id(user_id, &machine_id)
            .await
        {
            Ok(StatusCode::NO_CONTENT)
        } else {
            Err((
                StatusCode::NOT_FOUND,
                other_error("session not found").into(),
            ))
        }
    }
}

fn build_cors_layer(oidc_frontend_base_url: Option<&str>) -> tower_http::cors::CorsLayer {
    let mut origins = Vec::new();
    if let Some(base) = oidc_frontend_base_url
        && let Ok(url) = url::Url::parse(base)
        && let Ok(value) = HeaderValue::from_str(&url.origin().ascii_serialization())
    {
        origins.push(value);
    }
    if let Ok(raw) = std::env::var("ET_CORS_ALLOWED_ORIGINS") {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() || trimmed == "*" {
                continue;
            }
            if let Ok(url) = url::Url::parse(trimmed)
                && let Ok(value) = HeaderValue::from_str(&url.origin().ascii_serialization())
                && !origins.contains(&value)
            {
                origins.push(value);
            }
        }
    }
    let layer = tower_http::cors::CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::ACCEPT,
            header::HeaderName::from_static("x-internal-auth"),
        ]);
    if origins.is_empty() {
        layer
    } else {
        layer.allow_origin(origins).allow_credentials(true)
    }
}

fn request_is_https(req: &Request<axum::body::Body>) -> bool {
    if std::env::var("ET_COOKIE_SECURE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return true;
    }
    if req
        .headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
    {
        return true;
    }
    req.headers()
        .get(header::FORWARDED)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .any(|part| part.trim().eq_ignore_ascii_case("proto=https"))
        })
}

async fn secure_cookie_on_https_middleware(
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let is_https = request_is_https(&req);
    let mut response = next.run(req).await;
    if is_https {
        let mut updated = Vec::new();
        for value in response.headers().get_all(header::SET_COOKIE) {
            if let Ok(raw) = value.to_str() {
                let has_secure = raw
                    .split(';')
                    .skip(1)
                    .any(|attr| attr.trim().eq_ignore_ascii_case("secure"));
                if has_secure {
                    updated.push(value.clone());
                } else if let Ok(with_secure) = HeaderValue::from_str(&format!("{raw}; Secure")) {
                    updated.push(with_secure);
                } else {
                    updated.push(value.clone());
                }
            } else {
                updated.push(value.clone());
            }
        }
        if !updated.is_empty() {
            response.headers_mut().remove(header::SET_COOKIE);
            for value in updated {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
        }
    }
    response
}

/// Middleware that validates X-Internal-Auth for token-authenticated routes.
async fn internal_auth_middleware(
    expected_token: String,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    use subtle::ConstantTimeEq as _;

    if expected_token.is_empty() {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"error":"unauthorized: internal auth token is not configured"}"#,
            ))
            .unwrap();
    }

    let auth_header = req
        .headers()
        .get("X-Internal-Auth")
        .and_then(|v| v.to_str().ok());

    let authorized = auth_header.is_some_and(|token| {
        token.len() == expected_token.len()
            && bool::from(token.as_bytes().ct_eq(expected_token.as_bytes()))
    });

    if authorized {
        next.run(req).await
    } else {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"error":"unauthorized: invalid or missing X-Internal-Auth header"}"#,
            ))
            .unwrap()
    }
}

#[cfg(test)]
mod security_middleware_tests {
    use super::*;
    use tower::ServiceExt as _;

    #[test]
    fn request_is_https_detects_forwarded_headers() {
        let plain = Request::builder().uri("/").body(axum::body::Body::empty()).unwrap();
        assert!(!request_is_https(&plain));

        let xfp = Request::builder()
            .uri("/")
            .header("x-forwarded-proto", "https, http")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(request_is_https(&xfp));

        let fwd = Request::builder()
            .uri("/")
            .header(header::FORWARDED, "for=192.0.2.1;proto=https;by=203.0.113.43")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(request_is_https(&fwd));
    }

    #[tokio::test]
    async fn internal_auth_rejects_empty_and_mismatched_tokens() {
        let app_empty = Router::new()
            .route("/internal", get(|| async { StatusCode::OK }))
            .layer(axum_mw::from_fn(|req, next| {
                internal_auth_middleware(String::new(), req, next)
            }));
        let resp = app_empty
            .oneshot(
                Request::builder()
                    .uri("/internal")
                    .header("X-Internal-Auth", "")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let app_token = Router::new()
            .route("/internal", get(|| async { StatusCode::OK }))
            .layer(axum_mw::from_fn(|req, next| {
                internal_auth_middleware("secret-123".to_string(), req, next)
            }));
        let bad = app_token
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/internal")
                    .header("X-Internal-Auth", "wrong")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

        let ok = app_token
            .oneshot(
                Request::builder()
                    .uri("/internal")
                    .header("X-Internal-Auth", "secret-123")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn secure_cookie_middleware_appends_secure_only_on_https() {
        let app = Router::new()
            .route(
                "/login",
                post(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::SET_COOKIE, "id=abc; HttpOnly; SameSite=Lax; Path=/")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .layer(axum_mw::from_fn(secure_cookie_on_https_middleware));

        let http_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/login")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let http_cookie = http_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!http_cookie.contains("Secure"));

        let https_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/login")
                    .header("x-forwarded-proto", "https")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let https_cookie = https_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(https_cookie.contains("; Secure"));
    }
}
