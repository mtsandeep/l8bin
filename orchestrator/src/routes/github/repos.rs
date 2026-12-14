//! Repo browsing endpoints.

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;

use crate::AppState;
use crate::github;
use crate::github::repos::{BranchSummary, RepoDetail, RepoPage};
use litebin_common::error::ApiError;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RepoListQuery {
    pub page: Option<u32>,
    /// App mode: list this installation's repos.
    pub installation_id: Option<i64>,
    /// PAT mode: list this connection's repos (user repos the token sees).
    pub connection_id: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/github/repos",
    description = "Browse repositories visible to the active GitHub connection (paginated, searchable).",
    params(
        ("page" = Option<u32>, Query, description = "1-based page (100 per page, pushed-desc)"),
    ),
    responses(
        (status = 200, description = "Repos visible to the connected GitHub credential", body = RepoPage),
        (status = 401, description = "GitHub token expired — reconnect"),
        (status = 503, description = "GitHub not connected"),
    ),
    tag = "github",
    security(("session_auth" = [])),
)]
pub async fn list_repos(
    State(state): State<AppState>,
    Query(params): Query<RepoListQuery>,
) -> Result<Json<RepoPage>, ApiError> {
    let page = params.page.unwrap_or(1).max(1);
    let client = github::client_for_link(&state.db, params.connection_id, params.installation_id).await?;

    // Org installs with "all repositories" can be sorted by GitHub directly.
    let org: Option<(String,)> = match params.installation_id {
        Some(inst_id) => {
            sqlx::query_as(
                "SELECT account_login FROM github_installations \
                 WHERE id = ? AND account_type = 'Organization' AND repository_selection = 'all'",
            )
            .bind(inst_id)
            .fetch_optional(&state.db)
            .await?
        }
        None => None,
    };

    let page = match org {
        Some((login,)) => match client.list_org_repos(&login, page).await {
            Ok(page) => page,
            Err(err) => {
                // Sorting is an optimisation: fall back to the page walk if this org can't serve it.
                if matches!(err, github::GitHubApiError::AuthExpired | github::GitHubApiError::RateLimited) {
                    return Err(err.into());
                }
                client.list_installation_repos(page).await?
            }
        },
        None if params.installation_id.is_some() => client.list_installation_repos(page).await?,
        None => client.list_repos(page).await?,
    };

    Ok(Json(page))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RepoDetailQuery {
    /// Subfolder to scan for compose/Dockerfile detection (repo root when empty).
    pub path: Option<String>,
    /// App mode: scope to this installation (the one the repo was browsed under).
    pub installation_id: Option<i64>,
    /// PAT mode: scope to this connection.
    pub connection_id: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/github/repos/{owner}/{repo}",
    description = "Repository details: default branch, private flag, visibility, and update time.",
    params(
        ("owner" = String, Path, description = "Repo owner (user or org)"),
        ("repo" = String, Path, description = "Repo name"),
        ("path" = Option<String>, Query, description = "Subfolder for detection (root when omitted)"),
    ),
    responses(
        (status = 200, description = "Repo detail with compose/Dockerfile detection at the given folder", body = RepoDetail),
        (status = 404, description = "Repo not found"),
        (status = 503, description = "GitHub not connected"),
    ),
    tag = "github",
    security(("session_auth" = [])),
)]
pub async fn repo_detail(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    Query(params): Query<RepoDetailQuery>,
) -> Result<Json<RepoDetail>, ApiError> {
    let client = github::client_for_link(&state.db, params.connection_id, params.installation_id).await?;
    let path = params.path.as_deref().filter(|p| !p.trim().is_empty()).map(str::to_string);
    let detail = client.repo_detail(&owner, &repo, path.as_deref()).await?;
    Ok(Json(detail))
}

#[utoipa::path(
    get,
    path = "/github/repos/{owner}/{repo}/branches",
    description = "List branches for a repository.",
    params(
        ("owner" = String, Path, description = "Repo owner (user or org)"),
        ("repo" = String, Path, description = "Repo name"),
    ),
    responses(
        (status = 200, description = "Branch list", body = [BranchSummary]),
        (status = 404, description = "Repo not found"),
        (status = 503, description = "GitHub not connected"),
    ),
    tag = "github",
    security(("session_auth" = [])),
)]
pub async fn list_branches(
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    Query(params): Query<RepoDetailQuery>,
) -> Result<Json<Vec<BranchSummary>>, ApiError> {
    let client = github::client_for_link(&state.db, params.connection_id, params.installation_id).await?;
    let branches = client.list_branches(&owner, &repo).await?;
    Ok(Json(branches))
}
