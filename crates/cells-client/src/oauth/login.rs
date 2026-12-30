//! Authorization code flow with PKCE. The browser returns to a listener on localhost.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use super::tokens::{TokenSet, token_request};
use super::{CLIENT_ID, SCOPE};
use crate::http::body_limited;
use crate::{CellsError, Result, ServerUrl, TlsTrust};

/// The only redirect ports the server accepts.
const PORTS: std::ops::RangeInclusive<u16> = 3636..=3666;
const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub struct Login {
    pub username: String,
    pub tokens: TokenSet,
}

/// An open sign-in. Dropping it closes the listener.
pub struct LoginSession {
    /// To be opened in the system browser.
    pub authorize_url: String,
    http: reqwest::Client,
    token_url: String,
    redirect_uri: String,
    verifier: String,
    state: String,
    done_page: String,
    listeners: Vec<TcpListener>,
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    URL_SAFE_NO_PAD.encode(bytes)
}

async fn bind() -> Result<(u16, Vec<TcpListener>)> {
    for port in PORTS {
        let Ok(v4) = TcpListener::bind(("127.0.0.1", port)).await else {
            continue;
        };
        match TcpListener::bind(("::1", port)).await {
            Ok(v6) => return Ok((port, vec![v4, v6])),
            // Somebody else holds the port on IPv6 and would receive our callback.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(_) => return Ok((port, vec![v4])),
        }
    }
    Err(CellsError::server(
        "no_free_port",
        "all sign-in ports are in use",
    ))
}

async fn authorize_endpoint(http: &reqwest::Client, url: &ServerUrl) -> Result<String> {
    let response = http
        .get(url.join("/oidc/.well-known/openid-configuration"))
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let status = response.status().as_u16();
    let body = body_limited(response, 1 << 20).await?;
    if status != 200 {
        return Err(CellsError::from_status(status, "no sign-in metadata"));
    }
    let metadata: Value = serde_json::from_slice(&body)
        .map_err(|_| CellsError::server("not_cells", "unreadable sign-in metadata"))?;
    Ok(metadata["authorization_endpoint"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| url.join("/oidc/oauth2/auth")))
}

/// `done_page` is the static HTML the browser shows afterwards.
pub async fn begin_login(
    url: &ServerUrl,
    trust: &TlsTrust,
    done_page: String,
) -> Result<LoginSession> {
    let http = crate::http::client(trust)?;
    let endpoint = authorize_endpoint(&http, url).await?;
    let (port, listeners) = bind().await?;
    let redirect_uri = format!("http://localhost:{port}/servers/callback");
    let verifier = random_token();
    let state = random_token();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    let mut authorize = url::Url::parse(&endpoint)
        .map_err(|_| CellsError::server("not_cells", "invalid sign-in address"))?;
    // The address is handed to the operating system to open.
    if !matches!(authorize.scheme(), "http" | "https") {
        return Err(CellsError::server("not_cells", "invalid sign-in address"));
    }
    authorize.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", &redirect_uri),
        ("scope", SCOPE),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);

    Ok(LoginSession {
        authorize_url: authorize.into(),
        http,
        token_url: url.join("/oidc/oauth2/token"),
        redirect_uri,
        verifier,
        state,
        done_page,
        listeners,
    })
}

/// The callback of one request: the code, or the refusal of the server.
type Callback = std::result::Result<String, String>;

fn parse_callback(request_line: &str, state: &str) -> Option<Callback> {
    let mut parts = request_line.split(' ');
    let (method, target) = (parts.next()?, parts.next()?);
    if method != "GET" {
        return None;
    }
    let url = url::Url::parse("http://localhost")
        .ok()?
        .join(target)
        .ok()?;
    if url.path() != "/servers/callback" {
        return None;
    }
    let get = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    if get("state")? != state {
        return None;
    }
    match get("code") {
        Some(code) => Some(Ok(code)),
        None => Some(Err(get("error").unwrap_or_default())),
    }
}

async fn serve(mut stream: TcpStream, state: String, page: String) -> Option<Callback> {
    let mut request = Vec::new();
    let mut buf = [0u8; 2048];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf))
            .await
            .ok()?
            .ok()?;
        if read == 0 || request.len() + read > 16 * 1024 {
            return None;
        }
        request.extend_from_slice(&buf[..read]);
    }
    let text = String::from_utf8_lossy(&request);
    let callback = parse_callback(text.lines().next()?, &state);
    let (status, body) = match callback {
        Some(_) => ("200 OK", page.as_str()),
        None => ("400 Bad Request", ""),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // The sign-in succeeded even if the browser does not take the page.
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    callback
}

async fn accept(listeners: &[TcpListener]) -> std::io::Result<TcpStream> {
    let pending = listeners.iter().map(|l| Box::pin(l.accept()));
    let (result, _, _) = futures::future::select_all(pending).await;
    result.map(|(stream, _)| stream)
}

impl LoginSession {
    async fn callback(&self) -> Result<String> {
        // Each connection runs on its own, browsers open spare ones that stay silent.
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                stream = accept(&self.listeners) => {
                    connections.spawn(serve(stream?, self.state.clone(), self.done_page.clone()));
                }
                Some(done) = connections.join_next() => {
                    match done.ok().flatten() {
                        Some(Ok(code)) => return Ok(code),
                        Some(Err(_)) => return Err(CellsError::AuthRequired),
                        None => {}
                    }
                }
            }
        }
    }

    /// Waits for the browser and exchanges the code.
    pub async fn finish(self) -> Result<Login> {
        let code = tokio::time::timeout(TIMEOUT, self.callback())
            .await
            .map_err(|_| CellsError::server("login_timeout", "sign-in took too long"))??;
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", &code),
            ("redirect_uri", &self.redirect_uri),
            ("code_verifier", &self.verifier),
        ];
        let answer = token_request(&self.http, &self.token_url, &form).await?;
        let username = answer
            .id_token
            .as_deref()
            .and_then(username)
            .unwrap_or_default();
        Ok(Login {
            username,
            tokens: answer.into_set()?,
        })
    }
}

/// The signature is not checked: the token came straight from the token endpoint over TLS.
fn username(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?.trim_end_matches('=');
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    ["name", "preferred_username", "sub"]
        .iter()
        .find_map(|k| claims[*k].as_str().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_needs_path_and_state() {
        let ok = "GET /servers/callback?code=c&state=s HTTP/1.1";
        assert_eq!(parse_callback(ok, "s"), Some(Ok("c".into())));
        assert_eq!(parse_callback(ok, "other"), None);
        assert_eq!(
            parse_callback("GET /other?code=c&state=s HTTP/1.1", "s"),
            None
        );
        assert_eq!(
            parse_callback("POST /servers/callback?code=c&state=s HTTP/1.1", "s"),
            None
        );
        assert_eq!(
            parse_callback(
                "GET /servers/callback?error=access_denied&state=s HTTP/1.1",
                "s"
            ),
            Some(Err("access_denied".into()))
        );
    }

    async fn server() -> (wiremock::MockServer, ServerUrl) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        let payload = URL_SAFE_NO_PAD.encode(r#"{"name":"mara"}"#);
        let tokens = serde_json::json!({
            "access_token": "a", "refresh_token": "r", "expires_in": 3600,
            "id_token": format!("x.{payload}.y"),
        });
        Mock::given(method("GET"))
            .and(path("/oidc/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oidc/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens))
            .mount(&server)
            .await;
        let url = ServerUrl::parse(&server.uri()).unwrap();
        (server, url)
    }

    async fn get(port: u16, target: String) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn a_wrong_state_is_ignored_and_the_right_one_signs_in() {
        let (_server, url) = server().await;
        let session = begin_login(&url, &TlsTrust::default(), "done".into())
            .await
            .unwrap();
        let redirect = url::Url::parse(&session.redirect_uri).unwrap();
        let (port, state) = (redirect.port().unwrap(), session.state.clone());
        let login = tokio::spawn(session.finish());

        let refused = get(port, "/servers/callback?code=c&state=wrong".into()).await;
        assert!(refused.starts_with("HTTP/1.1 400"));
        let accepted = get(port, format!("/servers/callback?code=c&state={state}")).await;
        assert!(accepted.starts_with("HTTP/1.1 200") && accepted.ends_with("done"));
        assert_eq!(login.await.unwrap().unwrap().username, "mara");
    }

    #[tokio::test]
    async fn gives_up_after_five_minutes() {
        let (_server, url) = server().await;
        let session = begin_login(&url, &TlsTrust::default(), "done".into())
            .await
            .unwrap();
        tokio::time::pause();
        let error = session.finish().await.unwrap_err();
        assert!(matches!(error, CellsError::Server { code, .. } if code == "login_timeout"));
    }

    #[test]
    fn reads_the_name_claim() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"name":"mara"}"#);
        assert_eq!(username(&format!("x.{payload}.y")).as_deref(), Some("mara"));
    }
}
