//! GitHub App auth: RS256 JWT + cached installation tokens (1 h TTL).

use std::sync::OnceLock;

use dashmap::DashMap;
use serde::Deserialize;

use super::{API_BASE, GitHubApiError, USER_AGENT};

/// App credentials from the manifest flow (or manual paste).
#[derive(Debug, Clone)]
pub struct AppCredentials {
    pub app_id: i64,
    pub private_key_pem: String,
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    /// Unix seconds at which the token stops being valid.
    expires_at: i64,
}

/// installation id -> live token. Shared across handler tasks.
static INSTALLATION_TOKENS: OnceLock<DashMap<i64, CachedToken>> = OnceLock::new();

fn token_cache() -> &'static DashMap<i64, CachedToken> {
    INSTALLATION_TOKENS.get_or_init(DashMap::new)
}

/// Mint the short-lived App JWT (GitHub's max: 10 min).
fn app_jwt(app: &AppCredentials) -> Result<String, GitHubApiError> {
    let now = (chrono::Utc::now() - chrono::Duration::minutes(1)).timestamp();
    let exp = now + 600;
    let claims = serde_json::json!({ "iat": now, "exp": exp, "iss": app.app_id });
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(app.private_key_pem.as_bytes())
        .map_err(|e| GitHubApiError::Api { status: 502, message: format!("invalid GitHub App private key: {e}") })?;
    jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256), &claims, &key)
        .map_err(|e| GitHubApiError::Api { status: 502, message: format!("failed to sign App JWT: {e}") })
}

#[derive(Deserialize)]
struct InstallationTokenResponse {
    token: String,
    expires_at: String,
}

/// Fetch (or reuse) an installation access token.
pub async fn installation_token(app: &AppCredentials, installation_id: i64) -> Result<String, GitHubApiError> {
    let now = chrono::Utc::now().timestamp();
    // Refresh 10 min early.
    if let Some(entry) = token_cache().get(&installation_id)
        && now < entry.expires_at - 600
    {
        return Ok(entry.token.clone());
    }

    let jwt = app_jwt(app)?;
    let resp = super::http()
        .post(format!("{API_BASE}/app/installations/{installation_id}/access_tokens"))
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", USER_AGENT)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(GitHubApiError::from_response(status, &body));
    }
    let tok: InstallationTokenResponse = resp.json().await?;
    let expires_at = chrono::DateTime::parse_from_rfc3339(&tok.expires_at).map(|t| t.timestamp()).unwrap_or(now + 3300);
    token_cache().insert(installation_id, CachedToken { token: tok.token.clone(), expires_at });
    Ok(tok.token)
}

#[derive(Debug, Deserialize)]
pub struct GhInstallation {
    pub id: i64,
    pub account: GhAccount,
    pub repository_selection: Option<String>,
    pub suspended_by: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct GhAccount {
    pub login: String,
    #[serde(rename = "type")]
    pub account_type: Option<String>,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GhAppInfo {
    pub id: i64,
    pub slug: String,
}

/// Fetch the app's own identity (App-JWT auth) — used to validate pasted
/// credentials before storing them.
pub async fn get_app(app: &AppCredentials) -> Result<GhAppInfo, GitHubApiError> {
    let jwt = app_jwt(app)?;
    let resp = super::http()
        .get(format!("{API_BASE}/app"))
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", USER_AGENT)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(GitHubApiError::from_response(status, &body));
    }
    Ok(resp.json().await?)
}

/// List installations of the app (App-JWT auth).
pub async fn list_installations(app: &AppCredentials) -> Result<Vec<GhInstallation>, GitHubApiError> {
    let jwt = app_jwt(app)?;
    let resp = super::http()
        .get(format!("{API_BASE}/app/installations?per_page=100"))
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", USER_AGENT)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(GitHubApiError::from_response(status, &body));
    }
    Ok(resp.json().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    /// A throwaway key pair, generated for the signing test below. The public half is the
    /// PKCS#1 form `ring` takes, not the SPKI wrapper certificates use.
    const TEST_APP_KEY: &str = concat!(
        "-----BEGIN PRIVATE KEY-----\n",
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDBL+J+04Fqiima\n",
        "4b0ALMyTVh3t3nACEsKGYjp1QJYgCy1Iai07Ih6lRPWs3g3IDwVdJVKviUGrzWfi\n",
        "q/E9K8fkqfngoTRcNjffStAZzBHeaXNKlI23rg38bH6vRsDFSnkLEl+JRHGpI/KC\n",
        "9Mq3mP9q+fGSOvPf/TWQDqmdyod1veg6kiAN53pRbEkNQzFTEg5i80qQ04kffFyd\n",
        "W1dsiHn+TnDiGeYyS4OTxIwfD5JRCVnpYrOvXfMaFOBBTJiUXulPXtvrqrkkD9Ui\n",
        "jeNsWbxOVtMLAS9jJX9z91EJnpMw31m7SBV25JZkyL+WpJWvFAqPpXYY9BOedJmh\n",
        "zltQD7y9AgMBAAECggEAV+mSETPvx0tjXoOOjidU21GLoiUg5Jij5CKMRrJi/ucH\n",
        "LtZ+idPfjUcB465TKDDJuJcU9yOnemapeUnUqIklWIYPW60QVkwoBdmWNL8cfJGR\n",
        "MSXEDgvLeozm4513ePCIf8TXK/C1Jorgv75lB8K8rPJb/7cLJumj98/sWQ2Csk20\n",
        "ca5zXDegltpXweKTM1f62S3Pm1aMmNd86ZlYWbdZpox73Gqihbfk0/2HAJxdwc1a\n",
        "6mmSud0ewfR1v2bL69HV9/xkHs6cbL5t9Nrkvrhcx7yO/0ERW+NspBJoRO1Op/71\n",
        "d+nD2cvGn0Q7P/cyi/s40INmERX4+oiGjYpHJpKWMwKBgQDnawwj/IbaMyJCCJ4b\n",
        "sNyQXK2ywexUtcn1JIb21Qo8Ut76ha2M63u9+7OmqeNbxv48FXSXGdjFx40GtAeK\n",
        "Shs7K6XhiHD1KEE6jvZ7vGJxGUJfMmbSeSDu87AFz8j5zuSsNECyuDGo1wPZYqGw\n",
        "m59oNIE8SEAAMYErA2DRCF0HRwKBgQDVtTgYNWMBPYNxmO2BbhyzVUJJKFUd9Ecj\n",
        "bnVHBjf1JU2hQ45PqxNoZEftZp60kwEFIlfy+6kcuqwTfnDX7pUgHxwmhzy1NBjH\n",
        "gHsWCo8RoEoBS+M66xEhhU3NQEAIoGrC9l8/Yh8GXomwE3u6t7AUOibpcec43BGQ\n",
        "nm3pc0jl2wKBgGdrR3mtmPZac6ze/QmS+H7rbBS+5UbWFvMe59HXU0OyJUQACZc4\n",
        "hYxZt+d7dMfHHkbrr7b3LhD1JOkh+1yp0ZGX6AHqX9CvtLbevPh/L98rUqYIeDsH\n",
        "NtiSvs9aFI7PDxKGJ4O3HTo/HNFBatDqO0rua/Lstu1fMkJuuA2ylyBxAoGADh6d\n",
        "CCxu0CQqTRUXjBekWczmRkMd7I65LIQdx4WHqPDAAkmeW3EoJRuLDQpcrf2QcbBl\n",
        "My6ha76BpAAUoI+o1qh3iawhvK8me/fnKfuknDuE6DUFXF0vkpFmJIt8L5W5uAvj\n",
        "GyL2fcs9OZ7v69Q7E/sLmxzldAJGPtHY3TW6uUUCgYEAr7y7CKXGBjgcAUr5OJgg\n",
        "foNzUZISqFSgIEy9W2ttpkfP7fG1I2s1pDFd8ouTt285P0R84s2MYGGcqfpXnwlu\n",
        "2iJ9gyOEU8BNY7MMXLbxGzKvcUGa2hGjN8uEL3bkqxxJVeYI3qX632ThPiBFbuQX\n",
        "NzyjDL7mbjkx1kNGdKNEKB4=\n",
        "-----END PRIVATE KEY-----\n",
    );
    const TEST_APP_PUBLIC_KEY: &str = "3082010a0282010100c12fe27ed3816a8a299ae1bd002ccc93561dedde700212c286623a754096200b2d486a2d3b221ea544f5acde0dc80f055d2552af8941abcd67e2abf13d2bc7e4a9f9e0a1345c3637df4ad019cc11de69734a948db7ae0dfc6c7eaf46c0c54a790b125f894471a923f282f4cab798ff6af9f1923af3dffd35900ea99dca8775bde83a92200de77a516c490d433153120e62f34a90d3891f7c5c9d5b576c8879fe4e70e219e6324b8393c48c1f0f92510959e962b3af5df31a14e0414c98945ee94f5edbebaab9240fd5228de36c59bc4e56d30b012f63257f73f751099e9330df59bb481576e49664c8bf96a495af140a8fa57618f4139e7499a1ce5b500fbcbd0203010001";

    /// A bad key is a typed error, not a panic.
    #[test]
    fn app_jwt_rejects_bad_pem_without_panicking() {
        let app = AppCredentials { app_id: 123, private_key_pem: "not a pem".into() };
        let err = app_jwt(&app).unwrap_err();
        assert!(matches!(err, GitHubApiError::Api { status: 502, .. }), "{err}");
    }

    /// Signed for real and checked with `ring`: jsonwebtoken must be built with exactly
    /// one crypto backend, and GitHub has to accept what we sign.
    #[test]
    fn app_jwt_is_a_valid_rs256_token() {
        let app = AppCredentials { app_id: 123456, private_key_pem: TEST_APP_KEY.into() };
        let jwt = app_jwt(&app).expect("sign");
        let decode = |part: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).unwrap();

        let mut parts = jwt.split('.');
        let (header, claims) = (parts.next().unwrap(), parts.next().unwrap());
        let signature = decode(parts.next().unwrap());
        assert!(parts.next().is_none(), "a JWT has three parts");

        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            hex::decode(TEST_APP_PUBLIC_KEY).unwrap(),
        )
        .verify(format!("{header}.{claims}").as_bytes(), &signature)
        .expect("the signature must verify");

        let header: serde_json::Value = serde_json::from_slice(&decode(header)).unwrap();
        assert_eq!(header, serde_json::json!({ "alg": "RS256", "typ": "JWT" }));
        let claims: serde_json::Value = serde_json::from_slice(&decode(claims)).unwrap();
        assert_eq!(claims["iss"], serde_json::json!(123456));
        assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), 600);
        assert!(claims["iat"].as_i64().unwrap() <= chrono::Utc::now().timestamp());
    }
}
