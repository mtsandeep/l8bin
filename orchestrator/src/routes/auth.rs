use axum::{Json, extract::State, http::StatusCode};
use axum_login::{AuthSession, AuthnBackend};
use litebin_common::error::ApiError;
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::{backend::Credentials, backend::PasswordBackend};
use crate::db::models::User;

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LoginResponse {
    pub user: UserResponse,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UserResponse {
    pub id: String,
    pub username: String,
    pub email: Option<String>,
    pub is_admin: bool,
}

impl From<User> for UserResponse {
    fn from(user: User) -> Self {
        Self { id: user.id, username: user.username, email: user.email, is_admin: user.is_admin }
    }
}

#[utoipa::path(
    post,
    path = "/auth/login",
    request_body = LoginRequest,
    description = "Log in with username and password and create a session cookie.",
    responses(
        (status = 200, description = "Login successful", body = LoginResponse),
        (status = 401, description = "Invalid credentials"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "auth",
)]
pub async fn login(
    auth_session: AuthSession<PasswordBackend>,
    headers: axum::http::HeaderMap,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(creds): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, ApiError> {
    if !crate::rate_limit::allow(&headers, peer.map(|p| p.0.0), crate::rate_limit::Policy::Login) {
        tracing::warn!("login rate-limited");
        return Err(ApiError::too_many_requests("too many login attempts; retry shortly"));
    }
    tracing::info!("Login attempt for user: {}", creds.username);

    let credentials = Credentials { username: creds.username, password: creds.password };

    let user = match auth_session.authenticate(credentials).await {
        Ok(Some(user)) => {
            tracing::info!("User authenticated successfully");
            user
        }
        Ok(None) => {
            tracing::info!("Authentication failed: invalid credentials");
            return Err(ApiError::unauthorized("invalid username or password"));
        }
        Err(e) => {
            tracing::error!("Login authentication error: {:?}", e);
            return Err(ApiError::internal("internal server error"));
        }
    };

    if let Err(e) = auth_session.login(&user).await {
        tracing::error!("Failed to create session: {:?}", e);
        return Err(ApiError::internal("internal server error"));
    }

    tracing::info!("Login successful for user: {}", user.username);
    Ok(Json(LoginResponse { user: user.into() }))
}

#[utoipa::path(
    post,
    path = "/auth/logout",
    description = "Log out and destroy the current session.",
    responses(
        (status = 200, description = "Logged out successfully"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "auth",
    security(("session_auth" = [])),
)]
pub async fn logout(auth_session: AuthSession<PasswordBackend>) -> Result<StatusCode, ApiError> {
    auth_session.logout().await.map_err(|e| ApiError::internal(format!("failed to log out: {e}")))?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegisterRequest {
    pub username: String,
    pub password: String,
    pub email: Option<String>,
    /// Setup code printed by the installer, or by `litebin-orchestrator setup-code`.
    pub setup_code: String,
}

#[utoipa::path(
    post,
    path = "/auth/register",
    request_body = RegisterRequest,
    description = "Create the initial admin user. Only allowed while no users exist, and requires the setup code printed by the installer.",
    responses(
        (status = 200, description = "Registration successful", body = LoginResponse),
        (status = 403, description = "An account already exists, or the setup code is wrong"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "auth",
)]
pub async fn register(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<LoginResponse>, ApiError> {
    // Only allow registration when no users exist (initial admin setup)
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users").fetch_one(&state.db).await.map_err(|e| {
        tracing::error!("Registration failed: {:?}", e);
        ApiError::internal("internal server error")
    })?;

    if user_count > 0 {
        return Err(ApiError::forbidden("an admin account already exists"));
    }

    // The code stops anyone but the installer's operator from claiming a fresh server.
    let code_ok = crate::setup_code::verify(&state.db, &req.setup_code).await.map_err(|e| {
        tracing::error!("Registration failed: {:?}", e);
        ApiError::internal("internal server error")
    })?;
    if !code_ok {
        return Err(ApiError::forbidden("invalid setup code"));
    }

    let backend = PasswordBackend::new(state.db.clone());

    let user = match backend.create_user(&req.username, &req.password, req.email.as_deref(), true).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!("Register create user error: {:?}", e);
            return Err(ApiError::internal("internal server error"));
        }
    };

    // Auto-login after registration
    if let Err(e) = auth_session.login(&user).await {
        tracing::error!("Failed to create session after registration: {:?}", e);
        return Err(ApiError::internal("failed to create session"));
    }

    crate::setup_code::consume(&state.db).await;

    Ok(Json(LoginResponse { user: user.into() }))
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SetupResponse {
    pub needs_setup: bool,
}

#[utoipa::path(
    get,
    path = "/auth/setup",
    description = "Check whether initial setup (admin user creation) is needed.",
    responses(
        (status = 200, description = "Setup check response", body = SetupResponse),
        (status = 500, description = "Internal server error"),
    ),
    tag = "auth",
)]
pub async fn setup_check(State(state): State<AppState>) -> Result<Json<SetupResponse>, ApiError> {
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users").fetch_one(&state.db).await.map_err(|e| {
        tracing::error!("Setup check failed: {:?}", e);
        ApiError::internal("internal server error")
    })?;

    Ok(Json(SetupResponse { needs_setup: user_count == 0 }))
}

#[utoipa::path(
    get,
    path = "/auth/me",
    description = "Return the currently authenticated user.",
    responses(
        (status = 200, description = "Current user info", body = UserResponse),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "auth",
    security(("session_auth" = [])),
)]
pub async fn me(auth_session: AuthSession<PasswordBackend>) -> Result<Json<UserResponse>, ApiError> {
    match auth_session.user().await {
        Some(user) => Ok(Json(user.into())),
        None => Err(ApiError::unauthorized("authentication required")),
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ChangePasswordResponse {
    pub success: bool,
}

// --- Status endpoint ---

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StatusNode {
    pub name: String,
    pub status: String,
    pub version: Option<String>,
    pub architecture: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StatusResponse {
    pub version: String,
    pub user: UserResponse,
    pub nodes: Vec<StatusNode>,
    pub project_count: i64,
}

#[utoipa::path(
    get,
    path = "/status",
    description = "Return system status: version, current user, nodes, and project count.",
    responses(
        (status = 200, description = "System status", body = StatusResponse),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "auth",
    security(("session_auth" = [])),
)]
pub async fn status(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
) -> Result<Json<StatusResponse>, ApiError> {
    let user = match auth_session.user().await {
        Some(user) => user,
        None => return Err(ApiError::unauthorized("authentication required")),
    };

    let (nodes_result, project_count) = tokio::join!(
        sqlx::query_as::<_, litebin_common::types::Node>("SELECT * FROM nodes ORDER BY created_at ASC")
            .fetch_all(&state.db),
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects").fetch_one(&state.db),
    );

    let nodes: Vec<StatusNode> = match nodes_result {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(error = %e, "status: failed to fetch nodes");
            Vec::new()
        }
    }
    .into_iter()
    .map(|n| StatusNode {
        name: n.name,
        status: n.status.to_string(),
        version: n.version,
        architecture: n.architecture,
    })
    .collect();

    Ok(Json(StatusResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        user: user.into(),
        nodes,
        project_count: project_count.unwrap_or(0),
    }))
}

#[utoipa::path(
    post,
    path = "/auth/change-password",
    request_body = ChangePasswordRequest,
    description = "Change the current user's password after verifying the old one.",
    responses(
        (status = 200, description = "Password changed successfully", body = ChangePasswordResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "auth",
    security(("session_auth" = [])),
)]
pub async fn change_password(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Json(req): Json<ChangePasswordRequest>,
) -> Result<Json<ChangePasswordResponse>, ApiError> {
    let Some(user) = auth_session.user().await else {
        return Err(ApiError::unauthorized("authentication required"));
    };

    // Verify current password
    let credentials = Credentials { username: user.username.clone(), password: req.current_password };

    let backend = PasswordBackend::new(state.db.clone());
    match backend.authenticate(credentials).await {
        Ok(Some(_)) => {
            // Current password is correct, update to new password
            let new_password = req.new_password;
            let new_hash =
                tokio::task::spawn_blocking(move || bcrypt::hash(new_password.as_bytes(), bcrypt::DEFAULT_COST))
                    .await
                    .map_err(|e| ApiError::internal(format!("password hashing task failed: {e}")))?
                    .map_err(|e| ApiError::internal(format!("password hashing failed: {e}")))?;

            let now = chrono::Utc::now().timestamp();
            sqlx::query("UPDATE users SET password_hash = ?, updated_at = ? WHERE id = ?")
                .bind(&new_hash)
                .bind(now)
                .bind(&user.id)
                .execute(&state.db)
                .await?;

            Ok(Json(ChangePasswordResponse { success: true }))
        }
        Ok(None) => Err(ApiError::unauthorized("current password is incorrect")),
        Err(e) => Err(ApiError::internal(format!("authentication failed: {e}"))),
    }
}
