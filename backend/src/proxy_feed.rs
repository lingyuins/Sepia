//! Subscription feeds for proxy pools (phase 2, plan A).
//!
//! The gateway only consumes proxies reqwest can speak: `http`, `https`,
//! `socks5`, `socks5h`. Airport tunnel protocols (vmess/vless/trojan/ss) are
//! NOT proxies — they need a local client to expose a SOCKS/HTTP inlet — so
//! every such node is skipped and counted, and the console discloses the
//! count. Operators convert those subscriptions with clash/sing-box outside
//! the gateway and register the resulting local inlet as a static entry.
//!
//! Supported feed shapes: raw URI list, v2ray base64 list, Clash YAML
//! (`proxies:`), SIP008 JSON (all Shadowsocks, therefore fully skipped).
//! `auto` sniffs the body. Parsing is pure: no network, no storage.

use base64::Engine;
use serde::Deserialize;

/// One consumable proxy node extracted from a feed. Credentials are decoded
/// (percent-decoding applied) and stored encrypted by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedNode {
    pub scheme: String,
    pub host: String,
    pub port: i64,
    pub username: String,
    pub password: String,
}

impl FeedNode {
    /// Merge identity: two nodes describing the same endpoint and account are
    /// the same entry, so a refresh keeps its id and health state.
    pub fn identity(&self) -> (String, String, i64, String) {
        (
            self.scheme.clone(),
            self.host.clone(),
            self.port,
            self.username.clone(),
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Feed {
    pub nodes: Vec<FeedNode>,
    /// Nodes the gateway cannot consume (tunnel protocols, malformed lines).
    pub skipped: usize,
}

pub const FORMATS: &[&str] = &["auto", "raw", "v2ray", "clash", "sip008"];

pub fn validate_format(format: &str) -> Result<(), String> {
    if FORMATS.contains(&format) {
        Ok(())
    } else {
        Err("subscription format must be auto, raw, v2ray, clash or sip008".into())
    }
}

/// Parse a subscription body. `format` is one of [`FORMATS`]; an unknown
/// format is rejected rather than silently treated as raw.
pub fn parse_feed(format: &str, body: &str) -> Result<Feed, String> {
    validate_format(format)?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("subscription body is empty".into());
    }
    match format {
        "raw" => Ok(parse_lines(trimmed)),
        "v2ray" => Ok(parse_lines(&decode_base64(trimmed)?)),
        "clash" => parse_clash(trimmed),
        "sip008" => parse_sip008(trimmed),
        _ => {
            // auto: JSON documents are SIP008, a `proxies:` list is Clash,
            // otherwise try base64 (v2ray) and fall back to a raw URI list.
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                parse_sip008(trimmed)
            } else if trimmed.contains("proxies:") {
                parse_clash(trimmed)
            } else if let Ok(decoded) = decode_base64(trimmed) {
                if decoded.contains("://") {
                    Ok(parse_lines(&decoded))
                } else {
                    Ok(parse_lines(trimmed))
                }
            } else {
                Ok(parse_lines(trimmed))
            }
        }
    }
}

fn decode_base64(value: &str) -> Result<String, String> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&compact)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&compact))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&compact))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&compact))
        .map_err(|_| "subscription body is not valid base64".to_string())?;
    String::from_utf8(bytes).map_err(|_| "subscription body is not UTF-8".into())
}

/// One URI per line. Comments (`#`, `;`) and blank lines are ignored; any
/// scheme the gateway cannot speak counts as skipped.
fn parse_lines(body: &str) -> Feed {
    let mut feed = Feed::default();
    let mut seen = std::collections::HashSet::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        match parse_uri(line) {
            Some(node) => {
                if seen.insert(node.identity()) {
                    feed.nodes.push(node);
                }
            }
            None => feed.skipped += 1,
        }
    }
    feed
}

fn parse_uri(line: &str) -> Option<FeedNode> {
    let (scheme, _) = line.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !crate::proxy::SCHEMES.contains(&scheme.as_str()) {
        return None;
    }
    let url = url::Url::parse(line).ok()?;
    let host = url.host_str()?.to_string();
    if host.is_empty() {
        return None;
    }
    let port = url.port().unwrap_or(match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => 1080,
    }) as i64;
    Some(FeedNode {
        scheme,
        host,
        port,
        username: percent_decode(url.username()),
        password: percent_decode(url.password().unwrap_or("")),
    })
}

fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

#[derive(Deserialize)]
struct ClashDocument {
    proxies: Option<Vec<ClashProxy>>,
}

#[derive(Deserialize)]
struct ClashProxy {
    #[serde(rename = "type")]
    kind: String,
    server: Option<String>,
    port: Option<serde_yaml::Value>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

/// Clash YAML: only `type: http` / `type: socks5` nodes are consumable.
fn parse_clash(body: &str) -> Result<Feed, String> {
    let document: ClashDocument =
        serde_yaml::from_str(body).map_err(|e| format!("invalid clash subscription: {e}"))?;
    let proxies = document
        .proxies
        .ok_or_else(|| "clash subscription has no proxies list".to_string())?;
    let mut feed = Feed::default();
    let mut seen = std::collections::HashSet::new();
    for proxy in proxies {
        let scheme = match proxy.kind.to_ascii_lowercase().as_str() {
            "http" => "http",
            "socks5" => "socks5",
            _ => {
                feed.skipped += 1;
                continue;
            }
        };
        let Some(host) = proxy.server.filter(|host| !host.trim().is_empty()) else {
            feed.skipped += 1;
            continue;
        };
        let port = match proxy.port {
            Some(serde_yaml::Value::Number(number)) => number.as_i64(),
            Some(serde_yaml::Value::String(text)) => text.trim().parse::<i64>().ok(),
            _ => None,
        };
        let Some(port) = port.filter(|port| (1..=65535).contains(port)) else {
            feed.skipped += 1;
            continue;
        };
        let node = FeedNode {
            scheme: scheme.into(),
            host: host.trim().to_string(),
            port,
            username: proxy.username.unwrap_or_default(),
            password: proxy.password.unwrap_or_default(),
        };
        if seen.insert(node.identity()) {
            feed.nodes.push(node);
        }
    }
    Ok(feed)
}

/// SIP008 is a Shadowsocks-only format: every node needs a local converter,
/// so the whole document is skipped and the count disclosed.
fn parse_sip008(body: &str) -> Result<Feed, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid SIP008 subscription: {e}"))?;
    let servers = match &value {
        serde_json::Value::Array(items) => Some(items.len()),
        serde_json::Value::Object(map) => {
            map.get("servers").and_then(|s| s.as_array()).map(Vec::len)
        }
        _ => None,
    };
    let count = servers.ok_or_else(|| "SIP008 subscription has no servers list".to_string())?;
    Ok(Feed {
        nodes: Vec::new(),
        skipped: count,
    })
}

/// Subscription URLs frequently redirect (CDN/link services) and may be slow;
/// this client is separate from the inference client, which forbids redirects.
pub fn feed_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .user_agent(concat!("Sepia/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

/// Subscription links embed account tokens in the path/query. The console and
/// logs only ever see scheme + host; the full URL stays in the database and is
/// used solely for fetching.
pub fn mask_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or("");
            let port = parsed
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            let path = if parsed.path().trim_matches('/').is_empty() {
                String::new()
            } else {
                "/…".to_string()
            };
            format!("{}://{host}{port}{path}", parsed.scheme())
        }
        Err(_) => "(invalid url)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_list_keeps_http_and_socks_and_skips_tunnels() {
        let feed = parse_feed(
            "raw",
            "# comment\nhttp://user:p%40ss@proxy.example.com:8080\nsocks5://127.0.0.1:7890\nvmess://eyJhZGQiOiIxIn0=\nss://YWVz\n",
        )
        .unwrap();
        assert_eq!(feed.nodes.len(), 2);
        assert_eq!(feed.skipped, 2);
        assert_eq!(feed.nodes[0].username, "user");
        assert_eq!(feed.nodes[0].password, "p@ss");
        assert_eq!(feed.nodes[1].scheme, "socks5");
        assert_eq!(feed.nodes[1].port, 7890);
    }

    #[test]
    fn default_ports_and_deduplication() {
        let feed = parse_feed(
            "raw",
            "http://a.example.com\nhttp://a.example.com\nsocks5h://b.example.com\nhttps://c.example.com\n",
        )
        .unwrap();
        assert_eq!(feed.nodes.len(), 3);
        assert_eq!(feed.nodes[0].port, 80);
        assert_eq!(feed.nodes[1].port, 1080);
        assert_eq!(feed.nodes[2].port, 443);
    }

    #[test]
    fn v2ray_base64_decodes_to_the_same_nodes() {
        let raw = "http://p1.example.com:3128\nvmess://abc\n";
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let feed = parse_feed("v2ray", &encoded).unwrap();
        assert_eq!(feed.nodes.len(), 1);
        assert_eq!(feed.skipped, 1);
        assert_eq!(parse_feed("auto", &encoded).unwrap(), feed);
    }

    #[test]
    fn clash_yaml_extracts_http_and_socks5_only() {
        let feed = parse_feed(
            "clash",
            "proxies:\n  - name: h\n    type: http\n    server: h.example.com\n    port: 8080\n    username: u\n    password: p\n  - name: s\n    type: socks5\n    server: s.example.com\n    port: \"1080\"\n  - name: v\n    type: vmess\n    server: v.example.com\n    port: 443\n  - name: t\n    type: trojan\n    server: t.example.com\n    port: 443\n",
        )
        .unwrap();
        assert_eq!(feed.nodes.len(), 2);
        assert_eq!(feed.skipped, 2);
        assert_eq!(feed.nodes[0].password, "p");
        assert_eq!(feed.nodes[1].port, 1080);
    }

    #[test]
    fn sip008_is_fully_skipped_and_disclosed() {
        let feed = parse_feed(
            "sip008",
            r#"{"version":1,"servers":[{"id":"a","server":"s1","server_port":8388},{"id":"b","server":"s2","server_port":8388}]}"#,
        )
        .unwrap();
        assert!(feed.nodes.is_empty());
        assert_eq!(feed.skipped, 2);
    }

    #[test]
    fn auto_sniffs_each_shape() {
        assert_eq!(
            parse_feed("auto", "http://a.example.com:1\n")
                .unwrap()
                .nodes
                .len(),
            1
        );
        assert_eq!(
            parse_feed("auto", "proxies:\n  - {type: http, server: a, port: 1}\n")
                .unwrap()
                .nodes
                .len(),
            1
        );
        assert_eq!(parse_feed("auto", r#"{"servers":[]}"#).unwrap().skipped, 0);
    }

    #[test]
    fn invalid_inputs_are_rejected() {
        assert!(parse_feed("raw", "   ").is_err());
        assert!(parse_feed("nope", "http://a").is_err());
        assert!(parse_feed("v2ray", "!!!not base64!!!").is_err());
        assert!(parse_feed("clash", "proxies: [").is_err());
        assert!(parse_feed("sip008", "{}").is_err());
    }

    #[test]
    fn mask_url_hides_tokens() {
        assert_eq!(
            mask_url("https://airport.example.com/link/SECRET_TOKEN?sub=3&mu=4"),
            "https://airport.example.com/…"
        );
        assert_eq!(mask_url("http://127.0.0.1:7890"), "http://127.0.0.1:7890");
        assert_eq!(mask_url("not a url"), "(invalid url)");
    }
}
