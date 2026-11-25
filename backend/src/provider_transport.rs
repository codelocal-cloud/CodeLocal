//! Bounded HTTPS provider probes. DNS results are validated and pinned;
//! never use ambient proxies, redirects, custom headers or arbitrary paths.
use crate::ai_providers::Settings;
use reqwest::{
    Client,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

const MAX_RESPONSE: usize = 256 * 1024;
const MAX_ADDRESSES: usize = 16;
const DNS_TIMEOUT: Duration = Duration::from_secs(4);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeError {
    NetworkPolicy,
    Dns,
    Transport,
    Timeout,
    Upstream,
    Response,
}
impl ProbeError {
    pub fn code(self) -> &'static str {
        match self {
            Self::NetworkPolicy => "provider_network_denied",
            Self::Dns => "provider_dns_unavailable",
            Self::Transport => "provider_transport_failed",
            Self::Timeout => "provider_timeout",
            Self::Upstream => "provider_upstream_rejected",
            Self::Response => "provider_invalid_response",
        }
    }
}
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            // Conservative exclusion of special-purpose and non-global ranges.
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192
                    && (b == 168
                        || b == 0
                        || b == 88
                        || (b == 31 && c == 196)
                        || (b == 52 && c == 193)
                        || (b == 175 && c == 48)))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            // Global unicast only; exclude transition, special-purpose and docs.
            s[0] & 0xe000 == 0x2000
                && s[0] != 0x2002
                && s[0] != 0x3fff
                && !(s[0] == 0x2001 && (s[1] < 0x0200 || s[1] == 0x0db8))
        }
    }
}
fn validate_addresses(addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, ProbeError> {
    if addrs.is_empty() {
        return Err(ProbeError::Dns);
    }
    if addrs.len() > MAX_ADDRESSES || addrs.iter().any(|a| a.port() != 443 || !public_ip(a.ip())) {
        return Err(ProbeError::NetworkPolicy);
    }
    Ok(addrs)
}
pub(crate) fn endpoint(s: &Settings) -> Result<url::Url, ProbeError> {
    if !s.valid() {
        return Err(ProbeError::NetworkPolicy);
    }
    let suffix = match s.protocol.as_str() {
        "chat_completions" => "/chat/completions",
        "responses" => "/responses",
        "anthropic_messages" => "/messages",
        _ => return Err(ProbeError::NetworkPolicy),
    };
    url::Url::parse(&format!("{}{suffix}", s.base_url)).map_err(|_| ProbeError::NetworkPolicy)
}
pub(crate) fn request_parts(
    s: &Settings,
    model: &str,
    key: &str,
) -> Result<(HeaderMap, Value), ProbeError> {
    if !s.enabled || !s.models.iter().any(|m| m == model) {
        return Err(ProbeError::NetworkPolicy);
    }
    let mut h = HeaderMap::new();
    let mut secret = if s.protocol == "anthropic_messages" {
        HeaderValue::from_str(key)
    } else {
        let bearer = zeroize::Zeroizing::new(format!("Bearer {key}"));
        HeaderValue::from_str(&bearer)
    }
    .map_err(|_| ProbeError::Transport)?;
    secret.set_sensitive(true);
    let body = match s.protocol.as_str() {
        "chat_completions" => {
            h.insert(AUTHORIZATION, secret);
            json!({"model":model,"messages":[{"role":"user","content":"Reply with OK."}],"max_tokens":16,"stream":false})
        }
        "responses" => {
            h.insert(AUTHORIZATION, secret);
            json!({"model":model,"input":"Reply with OK.","max_output_tokens":16,"stream":false})
        }
        "anthropic_messages" => {
            h.insert("x-api-key", secret);
            h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            json!({"model":model,"messages":[{"role":"user","content":"Reply with OK."}],"max_tokens":16,"stream":false})
        }
        _ => return Err(ProbeError::Response),
    };
    Ok((h, body))
}
fn nonempty_text(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}
fn valid_response(protocol: &str, v: &Value) -> bool {
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return false;
    }
    match protocol {
        "chat_completions" => v["choices"].as_array().is_some_and(|a| {
            a.iter().any(|c| {
                nonempty_text(&c["message"]["content"]) && c["message"]["role"] == "assistant"
            })
        }),
        "responses" => {
            matches!(v["status"].as_str(), Some("completed" | "incomplete"))
                && v["output"].as_array().is_some_and(|a| {
                    a.iter().any(|item| {
                        item["type"] == "message"
                            && item["role"] == "assistant"
                            && item["content"].as_array().is_some_and(|c| {
                                c.iter().any(|p| {
                                    p["type"] == "output_text" && nonempty_text(&p["text"])
                                })
                            })
                    })
                })
        }
        "anthropic_messages" => {
            v["type"] == "message"
                && v["role"] == "assistant"
                && v["content"].as_array().is_some_and(|a| {
                    a.iter()
                        .any(|c| c["type"] == "text" && nonempty_text(&c["text"]))
                })
        }
        _ => false,
    }
}
pub(crate) fn transport_error(e: reqwest::Error) -> ProbeError {
    if e.is_timeout() {
        ProbeError::Timeout
    } else {
        ProbeError::Transport
    }
}
async fn read_response(mut response: reqwest::Response, protocol: &str) -> Result<(), ProbeError> {
    if !response.status().is_success() {
        return Err(ProbeError::Upstream);
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return Err(ProbeError::Response);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > MAX_RESPONSE.saturating_sub(bytes.len()) {
            return Err(ProbeError::Response);
        }
        bytes.extend_from_slice(&chunk);
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Response)?;
    if !valid_response(protocol, &v) {
        return Err(ProbeError::Response);
    }
    Ok(())
}
pub(crate) async fn probe(s: &Settings, model: &str, key: &str) -> Result<(), ProbeError> {
    let url = endpoint(s)?;
    let (headers, body) = request_parts(s, model, key)?;
    let client = pinned_client(&url, REQUEST_TIMEOUT).await?;
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = client
            .post(url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(transport_error)?;
        read_response(response, &s.protocol).await
    })
    .await
    .map_err(|_| ProbeError::Timeout)?
}
pub(crate) async fn pinned_client(url: &url::Url, timeout: Duration) -> Result<Client, ProbeError> {
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        return Err(ProbeError::NetworkPolicy);
    }
    let host = url.host_str().ok_or(ProbeError::NetworkPolicy)?.to_owned();
    // Absolute DNS name avoids resolver search suffixes. Override the exact
    // hostname in reqwest so a second lookup cannot change the destination.
    let fqdn = format!("{host}.");
    let addresses =
        tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((fqdn.as_str(), 443)))
            .await
            .map_err(|_| ProbeError::Timeout)?
            .map_err(|_| ProbeError::Dns)?;
    let addresses = validate_addresses(addresses.take(MAX_ADDRESSES + 1).collect())?;
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .resolve_to_addrs(&host, &addresses)
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .pool_max_idle_per_host(0)
        .build()
        .map_err(transport_error)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    fn settings(protocol: &str) -> Settings {
        Settings {
            name: "Fixture".into(),
            base_url: "https://api.example.com/v1".into(),
            protocol: protocol.into(),
            models: vec!["vendor/model".into()],
            model_labels: BTreeMap::new(),
            enabled: true,
        }
    }
    #[tokio::test]
    async fn actual_http_response_reader_enforces_status_shape_and_size() {
        // Test only the response reader against a disposable loopback fixture.
        // The production HTTPS probe cannot target this address.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, body, expected) in [
            (
                "200 OK",
                r#"{"choices":[{"message":{"role":"assistant","content":"OK"}}]}"#.to_owned(),
                Ok(()),
            ),
            (
                "401 Unauthorized",
                r#"{"error":"sensitive upstream text"}"#.to_owned(),
                Err(ProbeError::Upstream),
            ),
            ("302 Found", String::new(), Err(ProbeError::Upstream)),
            ("200 OK", "not JSON".to_owned(), Err(ProbeError::Response)),
            (
                "200 OK",
                "x".repeat(MAX_RESPONSE + 1),
                Err(ProbeError::Response),
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await.unwrap();
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            });
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let res = client.get(format!("http://{addr}/")).send().await.unwrap();
            assert_eq!(read_response(res, "chat_completions").await, expected);
            server.await.unwrap();
        }
        let mut s = settings("chat_completions");
        s.base_url = "https://127.0.0.1".into();
        assert_eq!(
            probe(&s, "vendor/model", "fixture-key").await,
            Err(ProbeError::NetworkPolicy)
        );
    }
    #[test]
    fn selected_model_is_exact_and_never_falls_back() {
        for protocol in ["chat_completions", "responses", "anthropic_messages"] {
            let mut s = settings(protocol);
            s.models.push("vendor/second:free".into());
            let (_, body) = request_parts(&s, "vendor/second:free", "fixture-key").unwrap();
            assert_eq!(body["model"], "vendor/second:free");
            assert!(request_parts(&s, "vendor/missing", "fixture-key").is_err());
            assert!(request_parts(&s, "auto", "fixture-key").is_err());
            s.enabled = false;
            assert!(request_parts(&s, "vendor/second:free", "fixture-key").is_err());
        }
    }
    #[test]
    fn public_address_policy_rejects_mixed_and_special_ranges() {
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::ffff:8.8.8.8",
            "64:ff9b::a00:1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "2002:a00:1::1",
            "3fff::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert_eq!(
            validate_addresses(vec![
                "8.8.8.8:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap()
            ]),
            Err(ProbeError::NetworkPolicy)
        );
        assert!(validate_addresses(vec!["8.8.8.8:80".parse().unwrap()]).is_err());
        assert!(validate_addresses(vec!["8.8.8.8:443".parse().unwrap(); 17]).is_err());
    }
    #[test]
    fn fixed_protocol_request_and_strict_response() {
        for (protocol, suffix, response) in [
            (
                "chat_completions",
                "/chat/completions",
                json!({"choices":[{"message":{"role":"assistant","content":"OK"}}]}),
            ),
            (
                "responses",
                "/responses",
                json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]}),
            ),
            (
                "anthropic_messages",
                "/messages",
                json!({"type":"message","role":"assistant","content":[{"type":"text","text":"OK"}]}),
            ),
        ] {
            let s = settings(protocol);
            assert_eq!(endpoint(&s).unwrap().path(), format!("/v1{suffix}"));
            let (h, body) = request_parts(&s, "vendor/model", "fixture-key").unwrap();
            assert_eq!(body["model"], "vendor/model");
            assert_eq!(body["stream"], false);
            let name = if protocol == "anthropic_messages" {
                "x-api-key"
            } else {
                "authorization"
            };
            assert!(h[name].is_sensitive());
            assert!(!body.to_string().contains("fixture-key"));
            assert!(valid_response(protocol, &response));
            assert!(!valid_response(protocol, &json!({"ok":true})));
            assert!(!valid_response(
                protocol,
                &json!({"error":{"message":"secret"}})
            ));
        }
    }
}
