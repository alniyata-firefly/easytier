//! 仅限管理员访问的管理通道（`-w`）热配置接口。

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::get,
};

use crate::{
    central_network::service::CentralNetworkService,
    management_channel::{
        ManagementChannelController, ManagementChannelError, ManagementChannelStatus,
    },
};

use super::{
    AppStateInner, HttpHandleError, authed_user_id, other_error, server_resources::ensure_admin,
    users::AuthSession,
};

#[derive(Debug, serde::Deserialize)]
struct UpdateManagementChannelReq {
    #[serde(default)]
    listeners: Vec<String>,
    #[serde(default)]
    advertised_urls: Vec<String>,
}

fn convert_error(error: ManagementChannelError) -> HttpHandleError {
    match error {
        ManagementChannelError::Invalid(message) | ManagementChannelError::Bind(message) => {
            (StatusCode::BAD_REQUEST, other_error(message).into())
        }
        ManagementChannelError::Database(message) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            other_error(message).into(),
        ),
    }
}

async fn require_admin(
    auth: &AuthSession,
    service: &CentralNetworkService,
) -> Result<(), HttpHandleError> {
    let user_id = authed_user_id(auth).await?;
    ensure_admin(&service.db, user_id)
        .await
        .map_err(|(status, mut error)| {
            if status == StatusCode::FORBIDDEN {
                error.0 = other_error("management channel settings require administrator access");
                error.0.code = Some("management_channel_forbidden".to_owned());
            }
            (status, error)
        })
}

async fn get_config(
    auth: AuthSession,
    Extension(service): Extension<Arc<CentralNetworkService>>,
    Extension(controller): Extension<Arc<ManagementChannelController>>,
) -> Result<Json<ManagementChannelStatus>, HttpHandleError> {
    require_admin(&auth, &service).await?;
    Ok(Json(controller.status().await))
}

async fn update_config(
    auth: AuthSession,
    Extension(service): Extension<Arc<CentralNetworkService>>,
    Extension(controller): Extension<Arc<ManagementChannelController>>,
    Json(req): Json<UpdateManagementChannelReq>,
) -> Result<Json<ManagementChannelStatus>, HttpHandleError> {
    require_admin(&auth, &service).await?;
    let status = controller
        .apply(req.listeners, req.advertised_urls)
        .await
        .map_err(convert_error)?;
    Ok(Json(status))
}

async fn reset_config(
    auth: AuthSession,
    Extension(service): Extension<Arc<CentralNetworkService>>,
    Extension(controller): Extension<Arc<ManagementChannelController>>,
) -> Result<Json<ManagementChannelStatus>, HttpHandleError> {
    require_admin(&auth, &service).await?;
    let status = controller
        .reset_to_defaults()
        .await
        .map_err(convert_error)?;
    Ok(Json(status))
}

async fn no_store(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

pub(super) fn router() -> Router<AppStateInner> {
    Router::new()
        .route(
            "/api/v1/server/management-channel",
            get(get_config).put(update_config).delete(reset_config),
        )
        .layer(middleware::from_fn(no_store))
}
