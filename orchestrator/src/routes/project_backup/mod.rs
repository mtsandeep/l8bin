mod agent_tokens;
mod direct_import;
mod discovery;
mod local_backup;
mod restore;
mod staged_restore;
mod types;

pub use agent_tokens::*;
pub use direct_import::*;
pub use discovery::*;
pub use local_backup::*;
pub use restore::*;
pub use staged_restore::*;
pub use types::*;

use axum::Extension;
use axum_login::AuthSession;

use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use litebin_common::error::ApiError;

pub(super) async fn caller_user_id(
    auth_session: &AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<String, ApiError> {
    if let Some(user) = auth_session.user().await {
        return Ok(user.id);
    }
    match token {
        Some(Extension(ctx)) => Ok(ctx.user_id),
        None => Err(ApiError::unauthorized("authentication required")),
    }
}

pub(super) fn default_true() -> bool {
    true
}
