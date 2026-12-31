use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rand::distr::{Alphanumeric, Distribution};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

use crate::apps;
use crate::config;

// Public OAuth client for installed apps, quoted from firebase-tools:
// https://github.com/firebase/firebase-tools/blob/e4f28d5083949ecfc37fef1b84380a14d1f2a589/src/api.ts#L10-L18
// An installed app cannot keep a secret (RFC 8252), so this is not confidential.
const DEFAULT_CLIENT_ID: &str =
    "563584335869-fgrhgmd47bqnekij5i8b5pr03ho849e6.apps.googleusercontent.com";
const DEFAULT_CLIENT_SECRET: &str = "j9iVZfS8kkCEFUPaAeJV0sAi";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const SCOPES: &str =
    "openid email https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/firebase";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const SA_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const SA_TOKEN_LIFETIME: u64 = 3600;

#[derive(Serialize, Deserialize)]
struct Credentials {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

pub fn login() -> Result<()> {
    let (client_id, client_secret) = oauth_client()?;
    let listener = bind_listener()?;
    let port = listener.local_addr()?.port();
    let redirect_uri = redirect_uri(port);
    let state = random_token(32);
    let code_verifier = random_token(64);
    let auth_url = authorization_url(&client_id, &redirect_uri, &state, &code_verifier)?;

    println!("Opening the browser to sign in...");
    println!("If it does not open automatically, visit:\n\n{auth_url}\n");
    let _ = open::that(auth_url.as_str());
    println!("Waiting for the authorization response on {redirect_uri} ...");

    let code = wait_for_code(&listener, &state, LOGIN_TIMEOUT)?;

    let http = crate::http::client();
    let token = exchange_code(
        &http,
        TOKEN_URL,
        &CodeExchange {
            code: &code,
            client_id: &client_id,
            client_secret: &client_secret,
            redirect_uri: &redirect_uri,
            code_verifier: &code_verifier,
        },
    )?;
    let refresh_token = token
        .refresh_token
        .clone()
        .context("no refresh token was returned; try `fad login` again")?;
    save_credentials(&Credentials {
        access_token: token.access_token.clone(),
        refresh_token,
        expires_at: now() + token.expires_in,
    })?;

    match token.id_token.as_deref().and_then(email_from_id_token) {
        Some(email) => println!("Logged in as {email}"),
        None => println!("Logged in successfully"),
    }
    if let Err(err) = apps::select_and_save(&token.access_token) {
        eprintln!("Warning: app selection failed: {err:#}");
        eprintln!(
            "Set app_id in {} manually",
            config::config_path()?.display()
        );
    }
    Ok(())
}

fn random_token(len: usize) -> String {
    Alphanumeric
        .sample_iter(&mut rand::rng())
        .take(len)
        .map(char::from)
        .collect()
}

fn code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn authorization_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_verifier: &str,
) -> Result<Url> {
    let mut url = Url::parse(AUTH_URL)?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPES)
        .append_pair("state", state)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("code_challenge", &code_challenge(code_verifier))
        .append_pair("code_challenge_method", "S256");
    Ok(url)
}

struct CodeExchange<'a> {
    code: &'a str,
    client_id: &'a str,
    client_secret: &'a str,
    redirect_uri: &'a str,
    code_verifier: &'a str,
}

fn exchange_code(
    http: &reqwest::blocking::Client,
    token_url: &str,
    exchange: &CodeExchange,
) -> Result<TokenResponse> {
    let resp = http
        .post(token_url)
        .form(&[
            ("code", exchange.code),
            ("client_id", exchange.client_id),
            ("client_secret", exchange.client_secret),
            ("redirect_uri", exchange.redirect_uri),
            ("code_verifier", exchange.code_verifier),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .context("failed to reach the token endpoint")?;
    if !resp.status().is_success() {
        let status = resp.status();
        bail!(
            "token exchange failed ({status}): {}",
            resp.text().unwrap_or_default()
        );
    }
    resp.json().context("failed to parse the token response")
}

pub fn logout() -> Result<()> {
    let path = credentials_path()?;
    if !path.exists() {
        println!("Not logged in");
        return Ok(());
    }
    let credentials: Option<Credentials> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    if let Some(credentials) = credentials {
        revoke_token(&credentials.refresh_token);
    }
    std::fs::remove_file(&path).with_context(|| format!("failed to remove {}", path.display()))?;
    println!("Logged out");
    Ok(())
}

fn revoke_token(token: &str) {
    let http = crate::http::client();
    match http.post(REVOKE_URL).form(&[("token", token)]).send() {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => eprintln!("Warning: token revocation failed ({})", resp.status()),
        Err(err) => eprintln!("Warning: could not reach the revocation endpoint: {err}"),
    }
}

pub fn get_access_token() -> Result<String> {
    if !credentials_path()?.exists() {
        if let Some(path) = service_account_path() {
            let sa = load_service_account(&path)?;
            return service_account_access_token(&sa);
        }
    }
    let mut credentials = load_credentials()?;
    if credentials.expires_at > now() + 60 {
        return Ok(credentials.access_token);
    }
    let (client_id, client_secret) = oauth_client()?;
    let http = crate::http::client();
    let resp = http
        .post(TOKEN_URL)
        .form(&[
            ("refresh_token", credentials.refresh_token.as_str()),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .context("failed to reach the token endpoint")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        bail!("failed to refresh the access token ({status}): {body}\nRun `fad login` again");
    }
    let token: TokenResponse = resp.json().context("failed to parse the token response")?;
    credentials.access_token = token.access_token.clone();
    credentials.expires_at = now() + token.expires_in;
    if let Some(refresh_token) = token.refresh_token {
        credentials.refresh_token = refresh_token;
    }
    save_credentials(&credentials)?;
    Ok(token.access_token)
}

#[derive(Debug, Deserialize)]
struct ServiceAccount {
    client_email: String,
    private_key: String,
    #[serde(default = "default_token_uri")]
    token_uri: String,
    #[serde(default)]
    private_key_id: Option<String>,
}

#[derive(Serialize)]
struct ServiceAccountClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}

fn default_token_uri() -> String {
    TOKEN_URL.to_string()
}

fn service_account_path() -> Option<PathBuf> {
    std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn load_service_account(path: &Path) -> Result<ServiceAccount> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "failed to read the service account key at {}",
            path.display()
        )
    })?;
    parse_service_account(&text)
}

fn parse_service_account(json: &str) -> Result<ServiceAccount> {
    serde_json::from_str(json).context("failed to parse the service account key JSON")
}

fn build_assertion(sa: &ServiceAccount, now: u64) -> Result<String> {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = sa.private_key_id.clone();
    let key = EncodingKey::from_rsa_pem(sa.private_key.as_bytes())
        .context("invalid service account private key")?;
    let claims = ServiceAccountClaims {
        iss: &sa.client_email,
        scope: SA_SCOPE,
        aud: &sa.token_uri,
        iat: now,
        exp: now + SA_TOKEN_LIFETIME,
    };
    encode(&header, &claims, &key).context("failed to sign the service account assertion")
}

fn service_account_access_token(sa: &ServiceAccount) -> Result<String> {
    let assertion = build_assertion(sa, now())?;
    let http = crate::http::client();
    request_service_account_token(&http, &sa.token_uri, &assertion)
}

fn request_service_account_token(
    http: &reqwest::blocking::Client,
    token_uri: &str,
    assertion: &str,
) -> Result<String> {
    let resp = http
        .post(token_uri)
        .form(&[("grant_type", JWT_BEARER_GRANT), ("assertion", assertion)])
        .send()
        .context("failed to reach the token endpoint")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        bail!(
            "service account token request failed ({status}): {}",
            service_account_token_error(&body)
        );
    }
    let token: TokenResponse = resp.json().context("failed to parse the token response")?;
    Ok(token.access_token)
}

fn service_account_token_error(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error_description")
                .or_else(|| value.get("error"))
                .and_then(|field| field.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string())
}

fn oauth_client() -> Result<(String, String)> {
    let oauth = config::load_optional()?
        .map(|c| c.oauth)
        .unwrap_or_default();
    Ok((
        oauth
            .client_id
            .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string()),
        oauth
            .client_secret
            .unwrap_or_else(|| DEFAULT_CLIENT_SECRET.to_string()),
    ))
}

fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn bind_listener() -> Result<TcpListener> {
    match TcpListener::bind(("127.0.0.1", 9005)) {
        Ok(listener) => Ok(listener),
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .context("failed to bind a local port for the OAuth redirect"),
    }
}

fn wait_for_code(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    listener
        .set_nonblocking(true)
        .context("failed to configure the local listener")?;
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            bail!("timed out waiting for the authorization response; run `fad login` again");
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                if let Some(code) = handle_connection(&mut stream, expected_state)? {
                    return Ok(code);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn handle_connection(stream: &mut TcpStream, expected_state: &str) -> Result<Option<String>> {
    let Some(path) = read_request_path(stream) else {
        respond(stream, "400 Bad Request", "Bad request");
        return Ok(None);
    };
    let Ok(url) = Url::parse(&format!("http://localhost{path}")) else {
        respond(stream, "400 Bad Request", "Bad request");
        return Ok(None);
    };
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if params.get("state").map(String::as_str) != Some(expected_state) {
        let has_callback_params = params.contains_key("code") || params.contains_key("error");
        if has_callback_params {
            respond(stream, "400 Bad Request", "State mismatch");
        } else {
            respond(stream, "404 Not Found", "Not found");
        }
        return Ok(None);
    }
    if let Some(error) = params.get("error") {
        respond(stream, "200 OK", "Login failed. You can close this tab.");
        bail!("authorization was denied: {error}");
    }
    match params.get("code") {
        Some(code) => {
            respond(
                stream,
                "200 OK",
                "Login successful. You can close this tab and return to the terminal.",
            );
            Ok(Some(code.clone()))
        }
        None => {
            respond(stream, "404 Not Found", "Not found");
            Ok(None)
        }
    }
}

fn read_request_path(stream: &mut TcpStream) -> Option<String> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).ok()?;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    request_line.split_whitespace().nth(1).map(str::to_string)
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let html = format!("<html><body><p>{body}</p></body></html>");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn credentials_path() -> Result<PathBuf> {
    Ok(config::config_dir()?.join("credentials.json"))
}

fn save_credentials(credentials: &Credentials) -> Result<()> {
    let dir = config::config_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let path = credentials_path()?;
    write_private_file(&path, &serde_json::to_vec_pretty(credentials)?)
        .with_context(|| format!("failed to write {}", path.display()))
}

fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path.parent().context("the path has no parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents)?;
    file.persist(path)?;
    Ok(())
}

fn load_credentials() -> Result<Credentials> {
    let path = credentials_path()?;
    let text = std::fs::read_to_string(&path).context(
        "not logged in; run `fad login` first, or set GOOGLE_APPLICATION_CREDENTIALS to a service account key",
    )?;
    serde_json::from_str(&text)
        .with_context(|| format!("failed to parse {}; run `fad login` again", path.display()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn email_from_id_token(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("email")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::Matcher;
    use std::io::Read;
    use std::net::TcpStream as ClientStream;
    use std::thread;

    fn request(addr: std::net::SocketAddr, path: &str) -> String {
        let mut stream = ClientStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }

    fn send_request(addr: std::net::SocketAddr, path: &str) -> thread::JoinHandle<String> {
        let path = path.to_string();
        thread::spawn(move || request(addr, &path))
    }

    #[test]
    fn wait_for_code_accepts_matching_state() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = send_request(addr, "/?code=abc123&state=st1");

        let code = wait_for_code(&listener, "st1", Duration::from_secs(5)).unwrap();

        assert_eq!(code, "abc123");
        assert!(client.join().unwrap().contains("200 OK"));
    }

    #[test]
    fn wait_for_code_ignores_unrelated_requests() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let favicon = request(addr, "/favicon.ico");
            let callback = request(addr, "/?code=abc123&state=st1");
            (favicon, callback)
        });

        let code = wait_for_code(&listener, "st1", Duration::from_secs(5)).unwrap();

        assert_eq!(code, "abc123");
        let (favicon, callback) = client.join().unwrap();
        assert!(favicon.contains("404 Not Found"));
        assert!(callback.contains("200 OK"));
    }

    #[test]
    fn wait_for_code_ignores_state_mismatch() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let forged = request(addr, "/?code=evil&state=wrong");
            let callback = request(addr, "/?code=abc123&state=st1");
            (forged, callback)
        });

        let code = wait_for_code(&listener, "st1", Duration::from_secs(5)).unwrap();

        assert_eq!(code, "abc123");
        let (forged, callback) = client.join().unwrap();
        assert!(forged.contains("400 Bad Request"));
        assert!(callback.contains("200 OK"));
    }

    #[test]
    fn wait_for_code_reports_denied_authorization() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = send_request(addr, "/?error=access_denied&state=st1");

        let err = wait_for_code(&listener, "st1", Duration::from_secs(5)).unwrap_err();

        assert!(err
            .to_string()
            .contains("authorization was denied: access_denied"));
        client.join().unwrap();
    }

    #[test]
    fn wait_for_code_ignores_error_without_matching_state() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let missing = request(addr, "/?error=access_denied");
            let wrong = request(addr, "/?error=access_denied&state=wrong");
            let callback = request(addr, "/?code=abc123&state=st1");
            (missing, wrong, callback)
        });

        let code = wait_for_code(&listener, "st1", Duration::from_secs(5)).unwrap();

        assert_eq!(code, "abc123");
        let (missing, wrong, callback) = client.join().unwrap();
        assert!(missing.contains("400 Bad Request"));
        assert!(wrong.contains("400 Bad Request"));
        assert!(callback.contains("200 OK"));
    }

    #[test]
    fn wait_for_code_times_out_without_response() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();

        let err = wait_for_code(&listener, "st1", Duration::from_millis(150)).unwrap_err();

        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn redirect_uri_uses_ipv4_loopback() {
        assert_eq!(redirect_uri(9005), "http://127.0.0.1:9005");
    }

    #[test]
    fn extracts_email_from_id_token_payload() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"email":"user@example.com"}"#);
        let token = format!("header.{payload}.signature");

        assert_eq!(
            email_from_id_token(&token).as_deref(),
            Some("user@example.com")
        );
    }

    #[test]
    fn returns_none_for_malformed_id_token() {
        assert_eq!(email_from_id_token("not-a-jwt"), None);
        assert_eq!(email_from_id_token("a.!!!.c"), None);
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"123"}"#);
        assert_eq!(email_from_id_token(&format!("a.{payload}.c")), None);
    }

    #[test]
    fn write_private_file_writes_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");

        write_private_file(&path, b"secret").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");

        write_private_file(&path, b"secret").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_replaces_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_private_file(&path, b"new").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn code_challenge_matches_rfc7636_example() {
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_token_is_alphanumeric_with_requested_length() {
        let token = random_token(64);
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(token, random_token(64));
    }

    #[test]
    fn authorization_url_carries_pkce_challenge() {
        let url = authorization_url("cid", "http://127.0.0.1:9005", "st1", "verifier").unwrap();

        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(params["client_id"], "cid");
        assert_eq!(params["redirect_uri"], "http://127.0.0.1:9005");
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["state"], "st1");
        assert_eq!(params["access_type"], "offline");
        assert_eq!(params["code_challenge"], code_challenge("verifier"));
        assert_eq!(params["code_challenge_method"], "S256");
        assert!(!url.as_str().contains("verifier"));
    }

    #[test]
    fn code_exchange_sends_pkce_verifier() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/token")
            .match_body(Matcher::AllOf(vec![
                Matcher::UrlEncoded("grant_type".into(), "authorization_code".into()),
                Matcher::UrlEncoded("code".into(), "abc123".into()),
                Matcher::UrlEncoded("client_id".into(), "cid".into()),
                Matcher::UrlEncoded("client_secret".into(), "cs".into()),
                Matcher::UrlEncoded("redirect_uri".into(), "http://127.0.0.1:9005".into()),
                Matcher::UrlEncoded("code_verifier".into(), "verifier".into()),
            ]))
            .with_body(r#"{"access_token":"at","expires_in":3600,"refresh_token":"rt"}"#)
            .create();

        let http = crate::http::client();
        let token = exchange_code(
            &http,
            &format!("{}/token", server.url()),
            &CodeExchange {
                code: "abc123",
                client_id: "cid",
                client_secret: "cs",
                redirect_uri: "http://127.0.0.1:9005",
                code_verifier: "verifier",
            },
        )
        .unwrap();

        assert_eq!(token.access_token, "at");
        assert_eq!(token.refresh_token.as_deref(), Some("rt"));
        mock.assert();
    }

    #[test]
    fn code_exchange_reports_failure_body() {
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/token")
            .with_status(400)
            .with_body(r#"{"error":"invalid_grant"}"#)
            .create();

        let http = crate::http::client();
        let err = exchange_code(
            &http,
            &format!("{}/token", server.url()),
            &CodeExchange {
                code: "abc123",
                client_id: "cid",
                client_secret: "cs",
                redirect_uri: "http://127.0.0.1:9005",
                code_verifier: "verifier",
            },
        )
        .err()
        .unwrap();

        assert!(err.to_string().contains("token exchange failed"));
        assert!(err.to_string().contains("invalid_grant"));
    }

    const TEST_PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCfwYtTneIRl8fL\nZQs1o7h35oapgKq4xkTKc49OXfZJBY5XNPuhQmODFKja4Xg6x+AcQcNeavfBg/cS\ndo9MN4oJPtwJr6s6bjr2cdLhCi2fCKYmm2GKEoprWcCHr92C7C2paO7A+zvHBr3E\nreg3C09MjjuIHBbWNr6WG6em8jVyamYKYP+i1Ybb8z1FfMWysAbOpyOiy5lMzt1j\nF6K+VV8MeGqWFWb+R9s5o6L7yXAmjh98mfkdy0qKbDwrOPYy17vcR8UEvlaqpi8t\nLNogE+/sUCEdr28T4iuFDcjFU2sQfXKCrIEW53sFQQyl4oaGCdKfkjqToPHfpKGt\n2dDJXHDTAgMBAAECggEAE7m2FlD8ROfUx4xmYe0hLczM+8jjS4VPoR+7phV7/3As\nLyBfoX2tA9ZdMwl76uYbCeIk2Vej18UPkLwK3YJODO4yBRAnuEM8DInpW9gB4g0T\nVtkApie7551hZF+Wnj/DM5O9Rx6+NsjiTZKbhZBj7jPxrdCqETEZPzeS784gQ0wl\nxvIiaQcEoHytWSB2LQCfZ+MxVQ7X7xh4gumlIBEpAJoytsGp3f0BOLpo9t9xO6qe\nYF4vcpUnrGZ4UVb24kQVJNjR9MFMgtMmSiB3TSXEmzwEVlphT8gR18gRtyH76zGM\nueN3I7KIGa8B5PN6i3CSiOp2Y68ky87p7p2Gs9+bwQKBgQDcCJb4nXx0686jshrN\nKhYUne25fGBVSXgxNOYdF5TB1EaVE6Hc7P0PRzsfMK0tabgSh64VGRQaliOhOFEx\nRNZrZu9GbIoK20POEaSizmOuouSEHH6c3A4U8b/+V+rLpBu0ZiVwXzV4ADwrFTF/\n71J3QV2X0sVBtl0o1JRnKEkx6QKBgQC53pzO3I4qoUOr/oJDBapiSvafq6pA6iSz\nKO/YGri8Cmkn3Cjbsy23ZE9nyVNuTBbnR0jHxk9ZaWVvTAP7ThXVTQrVex9gTnIp\ng5dbNO3TqtcQNkDnJ/d4JWcNZRD1DpDR3sSIlPgfvQsYXEIwQZReOz9p/k92HEEW\n+zPH/L87WwKBgHfKtWblVrzRJM86SB0qrJrM4H/7lvbX6PfhNObhz7s3NrYy2gzN\neXi37xgsCByRUgXEmKIj5S4UT5GWd527PIF8qQhOT1lZxrCKKnf4pYyOYpsKaGQ9\n6ey9MSnn84yq6+prMjbbnuCWQCu0fh6IzPzgOXRO69W60z1HfwQqiq8BAoGATX5e\n6nBSZbuutzr5nG/0Rd7zTEcKSN5WRsw+k18wvlWo2hGUh2UBHoEYCjGKM2ZN9kdm\nNMSduK2UuP58en5n4/KnHbKjtkd+mYhfxosezS1hVUUJclbbeqA9gvwsQb+86YNz\ndW6GtNTgl1t/zRbKgS86lTqObrQA/0/kmvDp2hkCgYBGxnAUQ2Zxm2h8D0M/dTWd\nRzE6PgnhIhhQJM2ydEwpOn9W9MnixCTVH3lZJ25WmtBhWLBoRFYj1KDDODD0sUIM\nJQSVN6ZtqSiYp86uq0W4AASfb4JwbBJqBmmbO8vTPX/RmN61Ou3edwm0lxlMZeSu\nVF203+OAA3KBE2OFlN243Q==\n-----END PRIVATE KEY-----\n";

    fn test_service_account(token_uri: &str) -> ServiceAccount {
        parse_service_account(
            &serde_json::json!({
                "type": "service_account",
                "client_email": "fad@my-project.iam.gserviceaccount.com",
                "private_key_id": "kid-123",
                "private_key": TEST_PRIVATE_KEY,
                "token_uri": token_uri,
            })
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn parses_service_account_key_fields() {
        let sa = parse_service_account(
            &serde_json::json!({
                "type": "service_account",
                "client_email": "fad@my-project.iam.gserviceaccount.com",
                "private_key": TEST_PRIVATE_KEY,
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(sa.client_email, "fad@my-project.iam.gserviceaccount.com");
        assert_eq!(sa.token_uri, TOKEN_URL);
    }

    #[test]
    fn rejects_non_service_account_json() {
        let err = parse_service_account(r#"{"client_id":"x"}"#).unwrap_err();
        assert!(err.to_string().contains("service account"));
    }

    #[test]
    fn assertion_carries_jwt_bearer_claims() {
        let sa = test_service_account("https://oauth2.googleapis.com/token");

        let assertion = build_assertion(&sa, 1_000_000).unwrap();

        let claims_segment = assertion.split('.').nth(1).unwrap();
        let bytes = URL_SAFE_NO_PAD.decode(claims_segment).unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(claims["iss"], "fad@my-project.iam.gserviceaccount.com");
        assert_eq!(claims["aud"], "https://oauth2.googleapis.com/token");
        assert_eq!(claims["scope"], SA_SCOPE);
        assert_eq!(claims["iat"], 1_000_000);
        assert_eq!(claims["exp"], 1_000_000 + 3600);
    }

    #[test]
    fn token_exchange_uses_jwt_bearer_grant() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/token")
            .match_body(Matcher::AllOf(vec![
                Matcher::UrlEncoded(
                    "grant_type".into(),
                    "urn:ietf:params:oauth:grant-type:jwt-bearer".into(),
                ),
                Matcher::UrlEncoded("assertion".into(), "signed-jwt".into()),
            ]))
            .with_body(r#"{"access_token":"sa-token","expires_in":3600}"#)
            .create();

        let http = crate::http::client();
        let token =
            request_service_account_token(&http, &format!("{}/token", server.url()), "signed-jwt")
                .unwrap();

        assert_eq!(token, "sa-token");
        mock.assert();
    }

    #[test]
    fn token_exchange_surfaces_error_body() {
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/token")
            .with_status(400)
            .with_body(r#"{"error":"invalid_grant","error_description":"bad key"}"#)
            .create();

        let http = crate::http::client();
        let err =
            request_service_account_token(&http, &format!("{}/token", server.url()), "signed-jwt")
                .unwrap_err();

        assert!(err.to_string().contains("bad key"));
    }
}
