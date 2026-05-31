use anyhow::{Context, Result, bail};
use chrono::{Duration, Utc};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::config::Credentials;

use super::pkce;

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTH_URL: &str = "https://claude.com/cai/oauth/authorize";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const API_BASE: &str = "https://api.anthropic.com";
const SCOPE: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    #[allow(dead_code)]
    token_type: Option<String>,
}

#[derive(Deserialize)]
struct OAuthProfileResponse {
    account: Option<OAuthProfileAccount>,
    organization: Option<OAuthProfileOrganization>,
}

#[derive(Deserialize)]
struct OAuthProfileAccount {
    uuid: Option<String>,
    email: Option<String>,
    email_address: Option<String>,
}

#[derive(Deserialize)]
struct OAuthProfileOrganization {
    uuid: Option<String>,
}

pub async fn login() -> Result<Credentials> {
    let pkce = pkce::generate_compact();
    let state = pkce::random_state_compact();
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("binding local OAuth callback port")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://localhost:{port}/callback");

    let mut auth_url = Url::parse(AUTH_URL)?;
    auth_url
        .query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state);

    eprintln!();
    eprintln!("  Starting local callback server on port {}...", port);
    eprintln!("  Opening Anthropic login in your browser...");
    eprintln!();
    eprintln!("  If the browser doesn't open, visit:");
    eprintln!("  {}", auth_url);
    eprintln!();

    let _ = open::that(auth_url.as_str());

    eprintln!("  Waiting for OAuth callback...");

    let code = wait_for_callback(listener, &state).await?;
    exchange_code(&code, &state, &pkce.verifier, &redirect_uri).await
}

async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    let (mut stream, _) = listener.accept().await?;

    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);

    let first_line = request.lines().next().unwrap_or("");
    let path = first_line.split_whitespace().nth(1).unwrap_or("");

    let query = path.split_once('?').map(|(_, query)| query).unwrap_or("");
    let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();

    let response_html = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
        <html><body style='font-family:sans-serif;max-width:500px;margin:80px auto;text-align:center'>\
        <h2>quotactl</h2><p>Authentication complete. You can close this tab.</p>\
        </body></html>\r\n";
    stream.write_all(response_html.as_bytes()).await?;

    if let Some(error) = params.get("error") {
        bail!("OAuth error: {}", error);
    }

    let state = params.get("state").map(|s| s.as_str()).unwrap_or("");
    if state != expected_state {
        bail!("OAuth state mismatch (possible CSRF)");
    }

    params
        .get("code")
        .cloned()
        .context("no code in OAuth callback")
}

async fn exchange_code(
    code: &str,
    state: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Credentials> {
    let client = reqwest::Client::new();
    let resp = client
        .post(TOKEN_URL)
        .json(&serde_json::json!({
            "grant_type": "authorization_code",
            "client_id": CLIENT_ID,
            "code": code,
            "redirect_uri": redirect_uri,
            "code_verifier": verifier,
            "state": state,
        }))
        .send()
        .await
        .context("token exchange request")?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("token exchange failed: {}", body);
    }

    let tok: TokenResponse = resp.json().await.context("parsing token response")?;
    let expires_at = tok
        .expires_in
        .map(|secs| Utc::now() + Duration::seconds(secs as i64));

    let creds = Credentials {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        expires_at,
        email: None,
        account_id: None,
    };

    Ok(enrich_credentials(&client, creds).await)
}

pub async fn refresh(creds: &Credentials) -> Result<Credentials> {
    let refresh_token = creds
        .refresh_token
        .as_deref()
        .context("no refresh token stored")?;

    let client = reqwest::Client::new();
    let resp = client
        .post(TOKEN_URL)
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": CLIENT_ID,
            "refresh_token": refresh_token,
            "scope": "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload",
        }))
        .send()
        .await
        .context("token refresh request")?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("token refresh failed: {}", body);
    }

    let tok: TokenResponse = resp.json().await.context("parsing refresh response")?;
    let expires_at = tok
        .expires_in
        .map(|secs| Utc::now() + Duration::seconds(secs as i64));

    let creds = Credentials {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token.or_else(|| creds.refresh_token.clone()),
        expires_at,
        email: creds.email.clone(),
        account_id: creds.account_id.clone(),
    };

    Ok(enrich_credentials(&client, creds).await)
}

async fn enrich_credentials(client: &reqwest::Client, mut creds: Credentials) -> Credentials {
    let Some(profile) = fetch_profile(client, &creds.access_token).await else {
        return creds;
    };

    if creds.email.is_none() {
        creds.email = profile.account.as_ref().and_then(|account| {
            account
                .email
                .clone()
                .or_else(|| account.email_address.clone())
        });
    }

    if creds.account_id.is_none() {
        creds.account_id = profile
            .account
            .and_then(|account| account.uuid)
            .or_else(|| profile.organization.and_then(|org| org.uuid));
    }

    creds
}

async fn fetch_profile(client: &reqwest::Client, token: &str) -> Option<OAuthProfileResponse> {
    let resp = client
        .get(format!("{}/api/oauth/profile", API_BASE))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    resp.json().await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_oauth_profile_identity_fields() {
        let profile: OAuthProfileResponse = serde_json::from_str(
            r#"{
                "account": {
                    "uuid": "acct-123",
                    "email": "person@example.com"
                },
                "organization": {
                    "uuid": "org-123"
                }
            }"#,
        )
        .expect("profile");

        let account = profile.account.expect("account");
        let organization = profile.organization.expect("organization");

        assert_eq!(account.uuid.as_deref(), Some("acct-123"));
        assert_eq!(account.email.as_deref(), Some("person@example.com"));
        assert_eq!(organization.uuid.as_deref(), Some("org-123"));
    }

    #[test]
    fn deserializes_oauth_profile_email_address_alias() {
        let profile: OAuthProfileResponse = serde_json::from_str(
            r#"{
                "account": {
                    "email_address": "person@example.com"
                }
            }"#,
        )
        .expect("profile");

        assert_eq!(
            profile
                .account
                .and_then(|account| account.email_address)
                .as_deref(),
            Some("person@example.com")
        );
    }
}
