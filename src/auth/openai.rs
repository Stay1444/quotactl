use anyhow::{Context, Result, bail};
use chrono::{Duration, Utc};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::config::Credentials;

use super::pkce;

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const SCOPE: &str = "openid profile email offline_access";
const CALLBACK_PORT: u16 = 1455;

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    id_token: Option<String>,
    #[allow(dead_code)]
    token_type: Option<String>,
}

#[derive(Deserialize, Default)]
struct IdTokenClaims {
    email: Option<String>,
    #[serde(rename = "https://api.openai.com/profile")]
    profile: Option<ProfileClaims>,
    #[serde(rename = "https://api.openai.com/auth")]
    auth: Option<AuthClaims>,
}

#[derive(Deserialize, Default)]
struct ProfileClaims {
    email: Option<String>,
}

#[derive(Deserialize, Default)]
struct AuthClaims {
    chatgpt_account_id: Option<String>,
}

pub async fn login() -> Result<Credentials> {
    let pkce = pkce::generate();
    let state = pkce::random_state();

    let mut auth_url = Url::parse(AUTH_URL)?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true");

    eprintln!();
    eprintln!(
        "  Starting local callback server on port {}...",
        CALLBACK_PORT
    );

    let listener = TcpListener::bind(("127.0.0.1", CALLBACK_PORT))
        .await
        .with_context(|| {
            format!(
                "binding port {} (is another process using it?)",
                CALLBACK_PORT
            )
        })?;

    eprintln!("  Opening OpenAI login in your browser...");
    eprintln!();
    eprintln!("  If the browser doesn't open, visit:");
    eprintln!("  {}", auth_url);
    eprintln!();

    let _ = open::that(auth_url.as_str());
    eprintln!("  Waiting for OAuth callback...");

    let code = wait_for_callback(listener, &state).await?;
    exchange_code(&code, &pkce.verifier).await
}

async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    let (mut stream, _) = listener.accept().await?;

    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);

    // Extract the request line: "GET /auth/callback?... HTTP/1.1"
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

async fn exchange_code(code: &str, verifier: &str) -> Result<Credentials> {
    let client = reqwest::Client::new();
    let resp = client
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", verifier),
        ])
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

    let claims = tok
        .id_token
        .as_deref()
        .and_then(decode_jwt_claims)
        .unwrap_or_default();

    Ok(Credentials {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        expires_at,
        email: claims
            .email
            .or_else(|| claims.profile.and_then(|profile| profile.email)),
        account_id: claims.auth.and_then(|auth| auth.chatgpt_account_id),
    })
}

pub async fn refresh(creds: &Credentials) -> Result<Credentials> {
    let refresh_token = creds
        .refresh_token
        .as_deref()
        .context("no refresh token stored")?;

    let client = reqwest::Client::new();
    let resp = client
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", refresh_token),
        ])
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

    let claims = tok
        .id_token
        .as_deref()
        .and_then(decode_jwt_claims)
        .unwrap_or_default();

    Ok(Credentials {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token.or_else(|| creds.refresh_token.clone()),
        expires_at,
        email: claims
            .email
            .or_else(|| claims.profile.and_then(|profile| profile.email))
            .or_else(|| creds.email.clone()),
        account_id: claims
            .auth
            .and_then(|auth| auth.chatgpt_account_id)
            .or_else(|| creds.account_id.clone()),
    })
}

fn decode_jwt_claims(token: &str) -> Option<IdTokenClaims> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let payload = token.split('.').nth(1)?;
    let padded = match payload.len() % 4 {
        2 => format!("{}==", payload),
        3 => format!("{}=", payload),
        _ => payload.to_string(),
    };
    let decoded = URL_SAFE_NO_PAD.decode(padded.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    fn jwt_with_payload(payload: &str) -> String {
        format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode("{}"),
            URL_SAFE_NO_PAD.encode(payload),
            "sig"
        )
    }

    #[test]
    fn decodes_openai_id_token_claims() {
        let token = jwt_with_payload(
            r#"{
                "email": "top@example.com",
                "https://api.openai.com/profile": {"email": "profile@example.com"},
                "https://api.openai.com/auth": {"chatgpt_account_id": "acct_123"}
            }"#,
        );

        let claims = decode_jwt_claims(&token).expect("claims");

        assert_eq!(claims.email.as_deref(), Some("top@example.com"));
        assert_eq!(
            claims.profile.and_then(|profile| profile.email).as_deref(),
            Some("profile@example.com")
        );
        assert_eq!(
            claims
                .auth
                .and_then(|auth| auth.chatgpt_account_id)
                .as_deref(),
            Some("acct_123")
        );
    }

    #[test]
    fn rejects_malformed_id_tokens() {
        assert!(decode_jwt_claims("not-a-jwt").is_none());
        assert!(decode_jwt_claims("a.not-base64.c").is_none());
    }
}
