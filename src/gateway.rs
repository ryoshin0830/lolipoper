//! Lolipop! AI Gateway client. Only `GET /v1/key` and `GET /v1/models`.

use crate::Result;
use serde::Deserialize;
use std::time::Duration;

pub const BASE_URL: &str = "https://ai-gateway.lolipop.jp";

/// The gateway. Release builds always use `BASE_URL`; debug builds accept
/// `LOLIPOPER_DEBUG_BASE_URL` so a local mock can stand in for manual checks.
pub fn base_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("LOLIPOPER_DEBUG_BASE_URL") {
        return u;
    }
    BASE_URL.to_string()
}

/// `data` of `GET /v1/key` (OpenRouter's `/api/v1/key` shape; amounts in JPY).
/// Only the fields lolipoper shows are kept.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct KeyInfo {
    #[serde(default)]
    pub label: String,
    pub limit: Option<f64>,
    pub usage: Option<f64>,
    pub expires_at: Option<String>,
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    output_modality: Option<String>,
}

fn get<T: serde::de::DeserializeOwned>(base: &str, path: &str, key: &str) -> Result<T> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let res = agent
        .get(format!("{base}{path}"))
        .header("Authorization", format!("Bearer {key}"))
        .call();
    match res {
        Ok(mut r) => Ok(r.body_mut().read_json::<Data<T>>()?.data),
        Err(ureq::Error::StatusCode(401 | 403)) => Err("the gateway rejected this key".into()),
        Err(ureq::Error::StatusCode(c)) => Err(format!("{path} returned HTTP {c}").into()),
        Err(e) => Err(e.into()),
    }
}

pub fn key_info(base: &str, key: &str) -> Result<KeyInfo> {
    get(base, "/v1/key", key)
}

/// IDs of text models only (`auto` has no `output_modality`, image models are dropped).
pub fn models(base: &str, key: &str) -> Result<Vec<String>> {
    Ok(get::<Vec<Model>>(base, "/v1/models", key)?
        .into_iter()
        .filter(|m| m.output_modality.as_deref() == Some("text"))
        .map(|m| m.id)
        .collect())
}

#[cfg(test)]
pub mod mock {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// Serves `count` requests with the same status and body.
    /// Returns the base URL and a receiver of each request's `Authorization` header.
    pub fn serve(
        count: usize,
        status: u16,
        body: &'static str,
    ) -> (String, mpsc::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for s in l.incoming().take(count) {
                let mut s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut auth = Vec::new();
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("authorization")
                    {
                        auth.push(v.trim().to_string());
                    }
                }
                let _ = tx.send(auth.join(","));
                write!(
                    s,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (base, rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_info_parses_and_sends_one_bearer_header() {
        let (base, rx) = mock::serve(
            1,
            200,
            r#"{"data":{"label":"dev","limit":1000,"limit_remaining":750.5,"limit_reset":null,
               "include_byok_in_limit":false,"budgets":[],"effective_budget":null,
               "usage":249.5,"expires_at":"2027-01-01T00:00:00Z"}}"#,
        );
        let k = key_info(&base, "test-key").unwrap();
        assert_eq!(rx.recv().unwrap(), "Bearer test-key");
        assert_eq!(k.label, "dev");
        assert_eq!(k.limit, Some(1000.0));
        assert_eq!(k.usage, Some(249.5));
        assert_eq!(k.expires_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    }

    #[test]
    fn key_info_null_limit() {
        let (base, _rx) = mock::serve(
            1,
            200,
            r#"{"data":{"label":"x","limit":null,"limit_remaining":null,"usage":0,"expires_at":null}}"#,
        );
        let k = key_info(&base, "k").unwrap();
        assert_eq!(k.limit, None);
        assert_eq!(k.expires_at, None);
    }

    #[test]
    fn rejected_key_is_an_error() {
        let (base, _rx) = mock::serve(1, 401, r#"{"error":{"message":"no"}}"#);
        let e = key_info(&base, "bad").unwrap_err().to_string();
        assert!(e.contains("rejected"), "{e}");
    }

    #[test]
    fn models_lists_text_models_in_order() {
        let (base, _rx) = mock::serve(
            1,
            200,
            r#"{"object":"list","data":[{"id":"auto","object":"model","created":0,"owned_by":"x",
               "byokRequired":false,"zdr":false},{"id":"claude-a","output_modality":"text"},
               {"id":"x/image","output_modality":"image"},{"id":"openai/gpt-6-sol","output_modality":"text"}]}"#,
        );
        assert_eq!(
            models(&base, "k").unwrap(),
            vec!["claude-a", "openai/gpt-6-sol"]
        );
    }
}
