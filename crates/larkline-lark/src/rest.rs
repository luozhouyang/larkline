//! Raw OpenAPI access for the endpoints the Channel SDK does not model.
//!
//! File comments, VC bot control, chat metadata, reactions and the QR app
//! registration device flow are plain REST endpoints. The TypeScript bridge
//! reached them through `rawClient` / a generic `request()`; here they go
//! through one small client that owns the tenant token cache.

use std::sync::Arc;
use std::time::{Duration, Instant};

use larkline_kernel::config::TenantBrand;
use serde_json::{Value, json};
use tokio::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum RestError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("lark api error {code}: {message}")]
    Api { code: i64, message: String },

    #[error("{0}")]
    Message(String),
}

pub type RestResult<T> = std::result::Result<T, RestError>;

#[derive(Debug)]
struct CachedToken {
    value: String,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct RestClient {
    client: reqwest::Client,
    base: String,
    app_id: String,
    app_secret: String,
    token: Arc<Mutex<Option<CachedToken>>>,
}

impl RestClient {
    pub fn new(
        tenant: TenantBrand,
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
    ) -> Self {
        let base = match tenant {
            TenantBrand::Feishu => "https://open.feishu.cn",
            TenantBrand::Lark => "https://open.larksuite.com",
        };
        Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("reqwest client"),
            base: base.to_string(),
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            token: Arc::new(Mutex::new(None)),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Tenant access token, cached until shortly before expiry.
    pub async fn tenant_token(&self) -> RestResult<String> {
        let mut cache = self.token.lock().await;
        if let Some(cached) = cache.as_ref()
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.value.clone());
        }

        let response = self
            .client
            .post(format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                self.base
            ))
            .json(&json!({ "app_id": self.app_id, "app_secret": self.app_secret }))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;

        let code = response.get("code").and_then(Value::as_i64).unwrap_or(0);
        if code != 0 {
            return Err(RestError::Api {
                code,
                message: response
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("tenant_access_token request failed")
                    .to_string(),
            });
        }

        let token = response
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                RestError::Message(
                    response
                        .get("msg")
                        .and_then(Value::as_str)
                        .unwrap_or("tenant_access_token missing or empty in response")
                        .to_string(),
                )
            })?
            .to_string();
        let ttl = response
            .get("expire")
            .and_then(Value::as_u64)
            .unwrap_or(7200);
        // Refresh a minute early so a long request never races expiry.
        let ttl = ttl.saturating_sub(60).max(30);

        *cache = Some(CachedToken {
            value: token.clone(),
            expires_at: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(token)
    }

    pub async fn get(&self, path: &str, query: &[(&str, &str)]) -> RestResult<Value> {
        self.request(reqwest::Method::GET, path, None, query).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> RestResult<Value> {
        self.request(reqwest::Method::POST, path, Some(body), &[])
            .await
    }

    pub async fn patch(&self, path: &str, body: &Value) -> RestResult<Value> {
        self.request(reqwest::Method::PATCH, path, Some(body), &[])
            .await
    }

    /// Drop a cached token if it matches `failed_token` (so a concurrent
    /// refresh that already installed a fresh token is preserved).
    pub async fn invalidate_token(&self, failed_token: &str) {
        let mut cache = self.token.lock().await;
        if cache
            .as_ref()
            .is_some_and(|cached| cached.value == failed_token)
        {
            *cache = None;
        }
    }

    /// Fetch bot identity (`(open_id, app_name)`) via `/open-apis/bot/v3/info`.
    pub async fn fetch_bot_info(&self) -> RestResult<(Option<String>, Option<String>)> {
        let value = self.get("/open-apis/bot/v3/info", &[]).await?;
        let bot = value.get("bot").unwrap_or(&value);
        let open_id = bot
            .get("open_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let name = bot
            .get("app_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        Ok((open_id, name))
    }

    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        query: &[(&str, &str)],
    ) -> RestResult<Value> {
        for attempt in 0..2 {
            let token = self.tenant_token().await?;
            let url = format!("{}{}", self.base, normalize_path(path));
            let mut request = self.client.request(method.clone(), url).bearer_auth(&token);
            if !query.is_empty() {
                request = request.query(query);
            }
            if let Some(body) = body {
                request = request.json(body);
            }

            let response = request.send().await?;
            let status = response.status();
            let text = response.text().await?;
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.invalidate_token(&token).await;
                continue;
            }
            if !status.is_success() {
                return Err(RestError::Message(format!(
                    "http {status} from {path}: {}",
                    truncate(&text, 300)
                )));
            }
            // Some endpoints answer 200 with an empty body; the TypeScript
            // client treats that as `{}` (`if (!text) return {}`) instead of a
            // JSON error.
            if text.trim().is_empty() {
                return Ok(Value::Object(Default::default()));
            }
            let value: Value = serde_json::from_str(&text)
                .map_err(|e| RestError::Message(format!("invalid json from {path}: {e}")))?;
            match parse_envelope(value) {
                Ok(data) => return Ok(data),
                Err(RestError::Api {
                    code: 99991663 | 99991661 | 99991664,
                    ..
                }) if attempt == 0 => {
                    self.invalidate_token(&token).await;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("token refresh retry loop exits within 2 attempts")
    }
}

/// Unwrap Feishu's `{ code, msg, data }` envelope.
fn parse_envelope(mut value: Value) -> RestResult<Value> {
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(RestError::Api {
            code,
            message: value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown lark error")
                .to_string(),
        });
    }
    if let Some(data) = value.as_object_mut().and_then(|obj| obj.remove("data")) {
        Ok(data)
    } else {
        Ok(value)
    }
}

fn normalize_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_data_envelope() {
        let value = parse_envelope(json!({ "code": 0, "msg": "ok", "data": { "x": 1 } })).unwrap();
        assert_eq!(value["x"], 1);
    }

    #[test]
    fn surfaces_api_errors() {
        let err = parse_envelope(json!({ "code": 99991663, "msg": "invalid token" })).unwrap_err();
        match err {
            RestError::Api { code, message } => {
                assert_eq!(code, 99991663);
                assert!(message.contains("invalid token"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn leaves_non_enveloped_payloads_alone() {
        let value = parse_envelope(json!({ "tenant_access_token": "t" })).unwrap();
        assert_eq!(value["tenant_access_token"], "t");
    }

    async fn spawn_mock_http<F>(handler: F) -> String
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, body) = handler(path, &req);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn refreshes_token_once_on_99991663_and_returns_empty_object_on_empty_200_body() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let token_calls = Arc::new(AtomicUsize::new(0));
        let api_calls = Arc::new(AtomicUsize::new(0));
        let tc = Arc::clone(&token_calls);
        let ac = Arc::clone(&api_calls);

        let base = spawn_mock_http(move |path, req| {
            if path.contains("tenant_access_token") {
                let n = tc.fetch_add(1, Ordering::SeqCst);
                let tok = if n == 0 { "tok_stale" } else { "tok_fresh" };
                (
                    200,
                    json!({ "code": 0, "tenant_access_token": tok, "expire": 7200 }).to_string(),
                )
            } else {
                ac.fetch_add(1, Ordering::SeqCst);
                if req.contains("Bearer tok_stale") {
                    (
                        200,
                        json!({ "code": 99991663, "msg": "invalid access token" }).to_string(),
                    )
                } else if req.contains("Bearer tok_fresh") {
                    // Empty 200 body must normalize to `{}` rather than `null`.
                    (200, String::new())
                } else {
                    (
                        401,
                        json!({ "code": 401, "msg": "unauthorized" }).to_string(),
                    )
                }
            }
        })
        .await;

        let mut client = RestClient::new(TenantBrand::Feishu, "app", "secret");
        client.base = base;

        let result = client.get("/open-apis/test", &[]).await.unwrap();
        assert_eq!(result, json!({}));
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
        assert_eq!(api_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn tenant_token_rejects_nonzero_code_without_caching() {
        let base = spawn_mock_http(|_path, _req| {
            (
                200,
                json!({ "code": 10003, "msg": "invalid app", "tenant_access_token": "" })
                    .to_string(),
            )
        })
        .await;

        let mut client = RestClient::new(TenantBrand::Feishu, "app", "bad");
        client.base = base;

        let err = client.tenant_token().await.unwrap_err();
        assert!(matches!(err, RestError::Api { code: 10003, .. }), "{err:?}");
        assert!(client.token.lock().await.is_none());
    }
}
