//! WASM plugin runtime: manifest/package validation, sandboxed wasmtime
//! execution, host capabilities, and the inference/admin hook surface.
//!
//! Plugins are core wasm modules exporting `handle` (and optionally `alloc`).
//! The host passes a JSON event as `{"event":..,"payload":..,"config":..}` and
//! reads back a JSON result. A plugin may call the imported `host_call` to use
//! kv/secret/http/log capabilities, permission-checked per manifest. Execution
//! is bounded by fuel (work) and an epoch deadline (wall clock); linear memory
//! is capped. No WASI is provided, so outbound network only flows through the
//! audited host http capability. Reverse sessions are owned by the host.

use crate::{KeyStore, Store, store::PluginRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use wasmtime::{Caller, Engine, Extern, Linker, Module, Store as WasmStore, StoreLimits};

pub const HOST_API: u64 = 1;
pub const MAX_PACKAGE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_WASM_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_UI_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_UI_FILES: usize = 128;
pub const MAX_IO_BYTES: usize = 1024 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 100;
pub const MAX_TIMEOUT_MS: u64 = 2000;
pub const DEFAULT_MEMORY_MIB: u64 = 16;
pub const MAX_MEMORY_MIB: u64 = 64;
pub const FUEL_PER_MS: u64 = 200_000;
const EPOCH_TICK_MS: u64 = 10;

pub const EVENTS: &[&str] = &[
    "relay.request.before_route",
    "relay.route.filter",
    "relay.request.before_upstream",
    "relay.response.before_send",
    "relay.completed",
    "relay.strategy",
    "provider.fetch",
    "provider.models",
    "plugin.migrate",
    "plugin.enabled",
    "plugin.disabled",
    "session.connected",
    "session.disconnected",
    "http.rpc",
];
pub const PERMISSIONS: &[&str] = &[
    "kv",
    "secret",
    "http",
    "log",
    "relay:read",
    "relay:write",
    "provider",
    "rpc:read",
    "rpc:write",
    "admin",
    "session",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_host_api")]
    pub host_api: u64,
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub http_origins: Vec<String>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_memory")]
    pub memory_mib: u64,
    #[serde(default)]
    pub config_schema: Value,
    #[serde(default)]
    pub ui: Option<UiManifest>,
}
fn default_host_api() -> u64 {
    HOST_API
}
fn default_entry() -> String {
    "handle".into()
}
fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_MS
}
fn default_memory() -> u64 {
    DEFAULT_MEMORY_MIB
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiManifest {
    #[serde(default = "default_ui_entry")]
    pub entry: String,
    #[serde(default)]
    pub title: String,
}
fn default_ui_entry() -> String {
    "index.html".into()
}

impl Manifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.host_api != HOST_API {
            return Err(format!("unsupported host_api {}", self.host_api));
        }
        if !valid_id(&self.id) {
            return Err("plugin id must match ^[a-z][a-z0-9-]{1,63}$".into());
        }
        if self.name.trim().is_empty() {
            return Err("plugin name required".into());
        }
        semver::Version::parse(&self.version).map_err(|_| "invalid semver version")?;
        if self.entry.trim().is_empty() {
            return Err("entry required".into());
        }
        for event in &self.events {
            if !EVENTS.contains(&event.as_str()) {
                return Err(format!("unknown event {event}"));
            }
        }
        for permission in &self.permissions {
            if !PERMISSIONS.contains(&permission.as_str()) {
                return Err(format!("unknown permission {permission}"));
            }
        }
        for origin in &self.http_origins {
            if url::Url::parse(origin).is_err() {
                return Err(format!("invalid http_origin {origin}"));
            }
        }
        if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT_MS {
            return Err(format!("timeout_ms must be 1..={MAX_TIMEOUT_MS}"));
        }
        if self.memory_mib == 0 || self.memory_mib > MAX_MEMORY_MIB {
            return Err(format!("memory_mib must be 1..={MAX_MEMORY_MIB}"));
        }
        if self
            .events
            .iter()
            .any(|e| e.starts_with("relay.") && e != "relay.completed")
            && !self.permissions.iter().any(|p| p == "relay:write")
        {
            return Err("relay rewrite events require relay:write permission".into());
        }
        if self.events.iter().any(|e| e.starts_with("session.")) && !self.has_permission("session")
        {
            return Err("session events require session permission".into());
        }
        if self.events.iter().any(|e| e.starts_with("provider."))
            && !self.permissions.iter().any(|p| p == "provider")
        {
            return Err("provider events require provider permission".into());
        }
        Ok(())
    }
    pub fn has_event(&self, event: &str) -> bool {
        self.events.iter().any(|item| item == event)
    }
    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions.iter().any(|item| item == permission)
    }
}
fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

pub struct Package {
    pub manifest: Manifest,
    pub wasm: Vec<u8>,
    pub ui: HashMap<String, Vec<u8>>,
    pub sha256: String,
}

pub fn parse_package(bytes: &[u8]) -> Result<Package, String> {
    use sha2::{Digest, Sha256};
    if bytes.len() > MAX_PACKAGE_BYTES {
        return Err("package exceeds 20 MiB".into());
    }
    let sha256 = hex::encode(Sha256::digest(bytes));
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|e| format!("invalid zip: {e}"))?;
    let mut manifest: Option<Manifest> = None;
    let mut wasm: Option<Vec<u8>> = None;
    let mut ui: HashMap<String, Vec<u8>> = HashMap::new();
    let mut decompressed = 0usize;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(|e| e.to_string())?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().replace('\\', "/");
        if name.contains("..") || name.starts_with('/') {
            return Err(format!("unsafe package path {name}"));
        }
        if name == "manifest.json" {
            let buffer = read_package_entry(
                &mut file,
                1024 * 1024,
                "manifest.json exceeds 1 MiB",
                &mut decompressed,
            )?;
            manifest = Some(serde_json::from_slice(&buffer).map_err(|e| format!("manifest: {e}"))?);
            continue;
        }
        if name == "plugin.wasm" {
            let buffer = read_package_entry(
                &mut file,
                MAX_WASM_BYTES,
                "plugin.wasm exceeds 16 MiB",
                &mut decompressed,
            )?;
            if !buffer.starts_with(b"\0asm") {
                return Err("plugin.wasm is not a wasm module".into());
            }
            wasm = Some(buffer);
            continue;
        }
        if let Some(relative) = name.strip_prefix("ui/") {
            if relative.is_empty() {
                return Err("empty ui path".into());
            }
            if ui.len() >= MAX_UI_FILES {
                return Err("ui exceeds 128 files".into());
            }
            let buffer = read_package_entry(
                &mut file,
                MAX_UI_FILE_BYTES,
                &format!("ui file {relative} exceeds 2 MiB"),
                &mut decompressed,
            )?;
            ui.insert(relative.to_string(), buffer);
            continue;
        }
        return Err(format!("unexpected package entry {name}"));
    }
    let manifest = manifest.ok_or("manifest.json missing")?;
    manifest.validate()?;
    let wasm = wasm.ok_or("plugin.wasm missing")?;
    if let Some(ui_manifest) = &manifest.ui
        && !ui.contains_key(&ui_manifest.entry)
    {
        return Err(format!("ui entry {} missing", ui_manifest.entry));
    }
    Ok(Package {
        manifest,
        wasm,
        ui,
        sha256,
    })
}

fn read_package_entry(
    file: &mut impl std::io::Read,
    limit: usize,
    error: &str,
    decompressed: &mut usize,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let remaining = MAX_PACKAGE_BYTES - *decompressed;
    let bound = limit.min(remaining);
    let mut buffer = Vec::new();
    file.take(bound as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|e| e.to_string())?;
    if buffer.len() > remaining {
        return Err("package decompressed content exceeds 20 MiB".into());
    }
    if buffer.len() > limit {
        return Err(error.into());
    }
    *decompressed += buffer.len();
    Ok(buffer)
}

/// Build the sandboxed iframe document: assets become data URLs, scripts run
/// with a one-time session token and a strict CSP that forbids direct network.
/// Relative bundle references and ES-module imports are rewritten against the
/// packaged ui/ tree; inline scripts are escaped so their source cannot close
/// the enclosing script element.
pub fn ui_document(record: &PluginRecord, session: &str) -> Result<String, String> {
    let Some(ui_manifest) = &record.manifest.ui else {
        return Err("plugin has no ui".into());
    };
    let bundle = record.ui_bundle.as_object().ok_or("invalid ui bundle")?;
    let mut entries: std::collections::BTreeMap<String, &Value> = std::collections::BTreeMap::new();
    for (path, encoded) in bundle {
        if let Some(normalized) = canonical_ui_path(path) {
            entries.insert(normalized, encoded);
        }
    }
    let entry_path = canonical_ui_path(&ui_manifest.entry).ok_or("ui entry missing")?;
    let entry_encoded = entries
        .get(&entry_path)
        .and_then(|value| value.as_str())
        .ok_or("ui entry missing")?;
    let entry_html = decode_base64_text(
        entry_encoded,
        "ui entry is not valid base64",
        "ui entry is not utf-8",
    )?;
    let mut js_sources: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for (path, encoded) in &entries {
        if path == &entry_path || mime_for(path) != "text/javascript" {
            continue;
        }
        let encoded = encoded.as_str().unwrap_or_default();
        let text = decode_base64_text(
            encoded,
            &format!("ui asset {path} is not valid base64"),
            &format!("ui asset {path} is not utf-8"),
        )?;
        js_sources.insert(path.clone(), text);
    }
    let js_paths: std::collections::BTreeSet<String> = js_sources.keys().cloned().collect();
    let mut builder = UiDocumentBuilder {
        entries,
        js_sources,
        js_paths,
        css_cache: HashMap::new(),
        css_visiting: std::collections::HashSet::new(),
    };
    let (document, head_offset, needs_import_map) =
        builder.rewrite_document(&entry_html, &entry_path);
    let import_map = if needs_import_map {
        builder.build_import_map()
    } else {
        String::new()
    };
    let session_literal = js_string_literal(session);
    let bridge = format!(
        "<script>window.__SEPIA_SESSION__={session_literal};window.sepia={{call:function(method,params){{return new Promise(function(resolve,reject){{var id=Math.random().toString(36).slice(2);function onMessage(event){{if(event.source!==window.parent)return;var data=event.data;if(!data||data.id!==id||data.session!==window.__SEPIA_SESSION__)return;window.removeEventListener('message',onMessage);if(data.error)reject(new Error(data.error));else resolve(data.result);}}window.addEventListener('message',onMessage);window.parent.postMessage({{id:id,session:window.__SEPIA_SESSION__,method:method,params:params||{{}}}},'*');}});}}}};</script>"
    );
    let csp = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'unsafe-inline' data:; style-src 'unsafe-inline' data:; img-src data:; connect-src 'none'; font-src data:;\">";
    let injection = format!("{csp}{import_map}{bridge}");
    let document = if let Some(offset) = head_offset {
        let mut result = String::with_capacity(document.len() + injection.len());
        result.push_str(&document[..offset]);
        result.push_str(&injection);
        result.push_str(&document[offset..]);
        result
    } else {
        format!("{injection}{document}")
    };
    Ok(document)
}

const UI_MODULE_PREFIX: &str = "@sepia-plugin-ui/";
const SKIP_SCRIPT_SRC_ATTRS: &[&str] = &[
    "src",
    "integrity",
    "crossorigin",
    "referrerpolicy",
    "fetchpriority",
];

fn canonical_ui_path(path: &str) -> Option<String> {
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments.join("/"))
    }
}

fn decode_base64_text(
    encoded: &str,
    base64_error: &str,
    utf8_error: &str,
) -> Result<String, String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| base64_error.to_string())?;
    String::from_utf8(bytes).map_err(|_| utf8_error.to_string())
}

fn js_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn escape_inline_script(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if source[i..].len() >= 8
                && source.as_bytes()[i..i + 8].eq_ignore_ascii_case(b"</script")
            {
                out.push_str("<\\/");
                out.push_str(&source[i + 2..i + 8]);
                i += 8;
                continue;
            }
            if source[i..].len() >= 4 && &source.as_bytes()[i..i + 4] == b"<!--" {
                out.push_str("\\x3C!--");
                i += 4;
                continue;
            }
        }
        let ch = source[i..].chars().next().expect("character boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn resolve_bundle_path(base_file: &str, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.is_empty() || reference.starts_with('#') {
        return None;
    }
    let lower = reference.to_ascii_lowercase();
    if reference.starts_with("//")
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("javascript:")
        || lower.starts_with("mailto:")
    {
        return None;
    }
    let path_part = reference.split(['?', '#']).next().unwrap_or("");
    if path_part.is_empty() {
        return None;
    }
    let mut segments: Vec<&str> = Vec::new();
    if !path_part.starts_with('/') {
        let base_dir = base_file.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        for segment in base_dir.split('/') {
            if !segment.is_empty() {
                segments.push(segment);
            }
        }
    }
    for segment in path_part.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments.join("/"))
    }
}

fn decode_html_entities(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    value
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

struct UiDocumentBuilder<'a> {
    entries: std::collections::BTreeMap<String, &'a Value>,
    js_sources: std::collections::BTreeMap<String, String>,
    js_paths: std::collections::BTreeSet<String>,
    css_cache: HashMap<String, String>,
    css_visiting: std::collections::HashSet<String>,
}

impl UiDocumentBuilder<'_> {
    fn raw_data_url(&self, path: &str) -> String {
        let encoded = self
            .entries
            .get(path)
            .and_then(|value| value.as_str())
            .unwrap_or("");
        format!("data:{};base64,{encoded}", mime_for(path))
    }

    fn data_url(&mut self, path: &str) -> String {
        if mime_for(path) != "text/css" {
            return self.raw_data_url(path);
        }
        if let Some(cached) = self.css_cache.get(path) {
            return cached.clone();
        }
        let raw = self.raw_data_url(path);
        if !self.css_visiting.insert(path.to_string()) {
            return raw;
        }
        let Some(encoded) = self
            .entries
            .get(path)
            .and_then(|value| value.as_str())
            .map(str::to_string)
        else {
            self.css_visiting.remove(path);
            return raw;
        };
        use base64::Engine;
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) else {
            self.css_visiting.remove(path);
            return raw;
        };
        let Ok(css) = String::from_utf8(bytes) else {
            self.css_visiting.remove(path);
            return raw;
        };
        let rewritten = self.rewrite_css(&css, path, None);
        let out = format!(
            "data:text/css;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(rewritten.as_bytes())
        );
        self.css_visiting.remove(path);
        self.css_cache.insert(path.to_string(), out.clone());
        out
    }

    fn rewrite_css(&mut self, css: &str, base_path: &str, preferred_quote: Option<char>) -> String {
        let bytes = css.as_bytes();
        let mut out = String::with_capacity(css.len());
        let mut i = 0;
        while i < bytes.len() {
            if starts_ignore_ascii_case(&bytes[i..], b"/*") {
                if let Some(end) = css[i + 2..].find("*/") {
                    let stop = i + 2 + end + 2;
                    out.push_str(&css[i..stop]);
                    i = stop;
                    continue;
                }
                out.push_str(&css[i..]);
                break;
            }
            if bytes[i] == b'\'' || bytes[i] == b'"' {
                let quote = bytes[i];
                let start = i;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == quote {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&css[start..i]);
                continue;
            }
            if starts_ignore_ascii_case(&bytes[i..], b"url(") {
                let start = i;
                let mut j = i + 4;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let (url, quote, after) = if j < bytes.len()
                    && (bytes[j] == b'\'' || bytes[j] == b'"')
                {
                    let q = bytes[j];
                    let content_start = j + 1;
                    let mut k = content_start;
                    while k < bytes.len() {
                        if bytes[k] == b'\\' {
                            k = (k + 2).min(bytes.len());
                        } else if bytes[k] == q {
                            break;
                        } else {
                            k += 1;
                        }
                    }
                    let content = css[content_start..k].to_string();
                    let mut end = if k < bytes.len() { k + 1 } else { k };
                    while end < bytes.len() && bytes[end] != b')' {
                        end += 1;
                    }
                    let after = if end < bytes.len() { end + 1 } else { end };
                    (content, Some(q as char), after)
                } else {
                    let content_start = j;
                    let mut k = content_start;
                    while k < bytes.len() && bytes[k] != b')' && !bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    let content = css[content_start..k].trim().to_string();
                    let mut end = k;
                    while end < bytes.len() && bytes[end] != b')' {
                        end += 1;
                    }
                    let after = if end < bytes.len() { end + 1 } else { end };
                    (content, None, after)
                };
                if let Some(target) = resolve_bundle_path(base_path, &url)
                    && self.entries.contains_key(&target)
                {
                    let data_url = self.data_url(&target);
                    let quote = preferred_quote.or(quote).unwrap_or('"');
                    out.push_str("url(");
                    out.push(quote);
                    out.push_str(&data_url);
                    out.push(quote);
                    out.push(')');
                    i = after;
                    continue;
                }
                out.push_str(&css[start..after]);
                i = after;
                continue;
            }
            if starts_ignore_ascii_case(&bytes[i..], b"@import") {
                let start = i;
                let mut j = i + 7;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'\'' || bytes[j] == b'"') {
                    let q = bytes[j];
                    let content_start = j + 1;
                    let mut k = content_start;
                    while k < bytes.len() {
                        if bytes[k] == b'\\' {
                            k = (k + 2).min(bytes.len());
                        } else if bytes[k] == q {
                            break;
                        } else {
                            k += 1;
                        }
                    }
                    let raw = &css[content_start..k];
                    if let Some(target) = resolve_bundle_path(base_path, raw)
                        && self.entries.contains_key(&target)
                    {
                        let data_url = self.data_url(&target);
                        let quote = preferred_quote.unwrap_or(q as char);
                        out.push_str(&css[start..j]);
                        out.push(quote);
                        out.push_str(&data_url);
                        out.push(quote);
                        // Leave layer(), supports() and media queries in the input.
                        i = (k + 1).min(bytes.len());
                        continue;
                    }
                }
            }
            let ch = css[i..].chars().next().expect("css character boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    fn rewrite_tag_urls(&mut self, tag: &str, attrs: &[HtmlAttr], base_path: &str) -> String {
        let mut replacements: Vec<(usize, usize, String)> = Vec::new();
        for attr in attrs {
            let Some(value) = &attr.value else {
                continue;
            };
            let raw = &tag[value.content_start..value.content_end];
            match attr.name.as_str() {
                "style" => {
                    let preferred = match value.quote {
                        Some(b'"') => '\'',
                        Some(b'\'') => '"',
                        _ => '\'',
                    };
                    let rewritten = self.rewrite_css(raw, base_path, Some(preferred));
                    if rewritten != raw {
                        let quote = value.quote.unwrap_or(b'"') as char;
                        replacements.push((
                            value.full_start,
                            value.full_end,
                            format!("{quote}{rewritten}{quote}"),
                        ));
                    }
                }
                "srcset" => {
                    let mut changed = false;
                    let mut parts = Vec::new();
                    for part in raw.split(',') {
                        let trimmed = part.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let mut pieces = trimmed.splitn(2, char::is_whitespace);
                        let url = pieces.next().unwrap_or("");
                        let descriptor = pieces.next().unwrap_or("").trim();
                        let decoded = decode_html_entities(url);
                        let new_url = if let Some(target) =
                            resolve_bundle_path(base_path, decoded.trim())
                            && self.entries.contains_key(&target)
                        {
                            changed = true;
                            self.data_url(&target)
                        } else {
                            url.to_string()
                        };
                        if descriptor.is_empty() {
                            parts.push(new_url);
                        } else {
                            parts.push(format!("{new_url} {descriptor}"));
                        }
                    }
                    if changed {
                        let quote = value.quote.unwrap_or(b'"') as char;
                        replacements.push((
                            value.full_start,
                            value.full_end,
                            format!("{quote}{}{quote}", parts.join(", ")),
                        ));
                    }
                }
                "src" | "href" | "poster" | "data" | "background" => {
                    let decoded = decode_html_entities(raw);
                    let Some(target) = resolve_bundle_path(base_path, decoded.trim()) else {
                        continue;
                    };
                    if !self.entries.contains_key(&target) {
                        continue;
                    }
                    let data_url = self.data_url(&target);
                    let quote = value.quote.unwrap_or(b'"') as char;
                    replacements.push((
                        value.full_start,
                        value.full_end,
                        format!("{quote}{data_url}{quote}"),
                    ));
                }
                _ => {}
            }
        }
        if replacements.is_empty() {
            return tag.to_string();
        }
        replacements.sort_by_key(|left| std::cmp::Reverse(left.0));
        let mut result = tag.to_string();
        for (start, end, replacement) in replacements {
            result.replace_range(start..end, &replacement);
        }
        result
    }

    fn rewrite_document(
        &mut self,
        document: &str,
        entry_path: &str,
    ) -> (String, Option<usize>, bool) {
        let bytes = document.as_bytes();
        let mut out = String::with_capacity(document.len() + 1024);
        let mut needs_import_map = false;
        let mut head_offset = None;
        let mut i = 0;
        while i < bytes.len() {
            let Some(relative) = document[i..].find('<') else {
                out.push_str(&document[i..]);
                break;
            };
            let lt = i + relative;
            if lt > i {
                out.push_str(&document[i..lt]);
            }
            if document[lt..].starts_with("<!--") {
                if let Some(end) = document[lt + 4..].find("-->") {
                    let stop = lt + 4 + end + 3;
                    out.push_str(&document[lt..stop]);
                    i = stop;
                } else {
                    out.push_str(&document[lt..]);
                    break;
                }
                continue;
            }
            if document[lt..].starts_with("<![CDATA[") {
                if let Some(end) = document[lt + 9..].find("]]>") {
                    let stop = lt + 9 + end + 3;
                    out.push_str(&document[lt..stop]);
                    i = stop;
                } else {
                    out.push_str(&document[lt..]);
                    break;
                }
                continue;
            }
            if document[lt..].starts_with("<!") || document[lt..].starts_with("<?") {
                if let Some(end) = document[lt..].find('>') {
                    let stop = lt + end + 1;
                    out.push_str(&document[lt..stop]);
                    i = stop;
                } else {
                    out.push_str(&document[lt..]);
                    break;
                }
                continue;
            }
            if document[lt..].starts_with("</") {
                if let Some(end) = document[lt..].find('>') {
                    let stop = lt + end + 1;
                    out.push_str(&document[lt..stop]);
                    i = stop;
                } else {
                    out.push_str(&document[lt..]);
                    break;
                }
                continue;
            }
            let Some(open_end) = find_tag_end(document, lt) else {
                out.push_str(&document[lt..]);
                break;
            };
            let tag = &document[lt..open_end];
            let parsed = parse_html_tag(tag);
            if parsed.name == "script" {
                let (closing_start, element_end) = find_raw_close(document, open_end, "script");
                let script_type = attr_decoded(tag, &parsed.attrs, "type").unwrap_or_default();
                let base_type = script_type
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let is_module = base_type == "module";
                let is_classic = base_type.is_empty()
                    || matches!(
                        base_type.as_str(),
                        "text/javascript"
                            | "application/javascript"
                            | "application/ecmascript"
                            | "text/ecmascript"
                    );
                let src =
                    attr_decoded(tag, &parsed.attrs, "src").map(|value| value.trim().to_string());
                let mut handled = false;
                if let Some(src) = src.as_deref()
                    && let Some(target) = resolve_bundle_path(entry_path, src)
                    && self.entries.contains_key(&target)
                {
                    if is_module && self.js_sources.contains_key(&target) {
                        needs_import_map = true;
                        let open = build_open_tag(tag, &parsed, SKIP_SCRIPT_SRC_ATTRS);
                        out.push_str(&open);
                        out.push_str("import ");
                        out.push_str(&js_string_literal(&module_key(&target)));
                        out.push_str(";</script>");
                        handled = true;
                    } else if is_classic && self.js_sources.contains_key(&target) {
                        let raw = self.js_sources.get(&target).cloned().unwrap_or_default();
                        let (rewritten, changed) =
                            rewrite_module_specifiers(&raw, &target, &self.js_paths);
                        if changed {
                            needs_import_map = true;
                        }
                        let open = build_open_tag(tag, &parsed, SKIP_SCRIPT_SRC_ATTRS);
                        out.push_str(&open);
                        let content = if has_attr(&parsed.attrs, "defer")
                            && !has_attr(&parsed.attrs, "async")
                        {
                            escape_inline_script(&deferred_script_source(&rewritten))
                        } else {
                            escape_inline_script(&rewritten)
                        };
                        out.push_str(&content);
                        out.push_str("</script>");
                        handled = true;
                    }
                }
                if handled {
                    i = element_end;
                    continue;
                }
                if src.is_none() {
                    let raw_content = &document[open_end..closing_start];
                    if is_module || is_classic {
                        let (rewritten, changed) =
                            rewrite_module_specifiers(raw_content, entry_path, &self.js_paths);
                        if changed {
                            needs_import_map = true;
                        }
                        out.push_str(tag);
                        out.push_str(&escape_inline_script(&rewritten));
                    } else {
                        out.push_str(tag);
                        out.push_str(raw_content);
                    }
                    out.push_str(&document[closing_start..element_end]);
                    i = element_end;
                    continue;
                }
                let rewritten_tag = self.rewrite_tag_urls(tag, &parsed.attrs, entry_path);
                out.push_str(&rewritten_tag);
                out.push_str(&document[open_end..element_end]);
                i = element_end;
                continue;
            }
            if parsed.name == "style" {
                let (closing_start, element_end) = find_raw_close(document, open_end, "style");
                let raw_content = &document[open_end..closing_start];
                let rewritten = self.rewrite_css(raw_content, entry_path, None);
                out.push_str(tag);
                out.push_str(&rewritten);
                out.push_str(&document[closing_start..element_end]);
                i = element_end;
                continue;
            }
            if matches!(
                parsed.name.as_str(),
                "textarea" | "title" | "xmp" | "iframe" | "noembed" | "noframes"
            ) {
                let (_, element_end) = find_raw_close(document, open_end, &parsed.name);
                let rewritten_tag = self.rewrite_tag_urls(tag, &parsed.attrs, entry_path);
                out.push_str(&rewritten_tag);
                out.push_str(&document[open_end..element_end]);
                i = element_end;
                continue;
            }
            if parsed.name == "plaintext" {
                out.push_str(tag);
                out.push_str(&document[open_end..]);
                break;
            }
            let rewritten_tag = self.rewrite_tag_urls(tag, &parsed.attrs, entry_path);
            out.push_str(&rewritten_tag);
            if parsed.name == "head" && !parsed.self_closing && head_offset.is_none() {
                head_offset = Some(out.len());
            }
            i = open_end;
        }
        (out, head_offset, needs_import_map)
    }

    fn build_import_map(&self) -> String {
        let mut json = String::from("{\"imports\":{");
        for (index, (path, source)) in self.js_sources.iter().enumerate() {
            if index > 0 {
                json.push(',');
            }
            let (rewritten, _) = rewrite_module_specifiers(source, path, &self.js_paths);
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(rewritten.as_bytes());
            let data_url = format!("data:text/javascript;base64,{encoded}");
            json.push_str(&js_string_literal(&module_key(path)));
            json.push(':');
            json.push_str(&js_string_literal(&data_url));
        }
        json.push_str("}}");
        format!("<script type=\"importmap\">{json}</script>")
    }
}

fn module_key(path: &str) -> String {
    format!("{UI_MODULE_PREFIX}{path}")
}

fn starts_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn js_template_literal(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len() + 2);
    out.push('`');
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                out.push_str("\\\\");
                i += 1;
            }
            b'`' => {
                out.push_str("\\`");
                i += 1;
            }
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => {
                out.push_str("\\${");
                i += 2;
            }
            b'\r' => {
                out.push_str("\\r");
                i += 1;
            }
            b'<' if (bytes[i..].len() >= 8
                && bytes[i..i + 8].eq_ignore_ascii_case(b"</script"))
                || (bytes[i..].len() >= 4 && &bytes[i..i + 4] == b"<!--") =>
            {
                out.push_str("\\x3C");
                i += 1;
            }
            _ => {
                let ch = value[i..].chars().next().expect("character boundary");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out.push('`');
    out
}

fn deferred_script_source(source: &str) -> String {
    format!(
        "(function(){{var code={};function run(){{var script=document.createElement('script');script.textContent=code;(document.head||document.documentElement).appendChild(script);}}if(document.readyState==='loading'){{document.addEventListener('readystatechange',function onReady(){{if(document.readyState!=='interactive')return;document.removeEventListener('readystatechange',onReady);run();}});}}else{{run();}}}})();",
        js_template_literal(source)
    )
}

struct HtmlAttr {
    name: String,
    attr_start: usize,
    attr_end: usize,
    value: Option<HtmlAttrValue>,
}

struct HtmlAttrValue {
    content_start: usize,
    content_end: usize,
    full_start: usize,
    full_end: usize,
    quote: Option<u8>,
}

struct ParsedTag {
    name: String,
    name_end: usize,
    attrs: Vec<HtmlAttr>,
    self_closing: bool,
}

fn parse_html_tag(tag: &str) -> ParsedTag {
    let bytes = tag.as_bytes();
    let mut i = if bytes.is_empty() { 0 } else { 1 };
    let name_start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/'
    {
        i += 1;
    }
    let name_end = i;
    let name = tag[name_start..name_end].to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'>' {
            break;
        }
        if bytes[i] == b'/' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                self_closing = true;
            }
            i += 1;
            continue;
        }
        let attr_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == attr_start {
            i += 1;
            continue;
        }
        let attr_name_end = i;
        let attr_name = tag[attr_start..attr_name_end].to_ascii_lowercase();
        let mut eq = attr_name_end;
        while eq < bytes.len() && bytes[eq].is_ascii_whitespace() {
            eq += 1;
        }
        let mut value = None;
        let attr_end;
        if eq < bytes.len() && bytes[eq] == b'=' {
            let mut j = eq + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let quote = bytes[j];
                let full_start = j;
                j += 1;
                let content_start = j;
                while j < bytes.len() && bytes[j] != quote {
                    j += 1;
                }
                let content_end = j;
                if j < bytes.len() && bytes[j] == quote {
                    j += 1;
                }
                value = Some(HtmlAttrValue {
                    content_start,
                    content_end,
                    full_start,
                    full_end: j,
                    quote: Some(quote),
                });
                attr_end = j;
            } else if j < bytes.len() && bytes[j] == b'>' {
                value = Some(HtmlAttrValue {
                    content_start: j,
                    content_end: j,
                    full_start: j,
                    full_end: j,
                    quote: None,
                });
                attr_end = j;
            } else {
                let full_start = j;
                let content_start = j;
                while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                    j += 1;
                }
                value = Some(HtmlAttrValue {
                    content_start,
                    content_end: j,
                    full_start,
                    full_end: j,
                    quote: None,
                });
                attr_end = j;
            }
        } else {
            attr_end = attr_name_end;
        }
        attrs.push(HtmlAttr {
            name: attr_name,
            attr_start,
            attr_end,
            value,
        });
        i = attr_end;
    }
    ParsedTag {
        name,
        name_end,
        attrs,
        self_closing,
    }
}

fn attr_decoded(tag: &str, attrs: &[HtmlAttr], name: &str) -> Option<String> {
    let attr = attrs.iter().find(|attr| attr.name == name)?;
    let value = attr.value.as_ref()?;
    Some(decode_html_entities(
        &tag[value.content_start..value.content_end],
    ))
}

fn has_attr(attrs: &[HtmlAttr], name: &str) -> bool {
    attrs.iter().any(|attr| attr.name == name)
}

fn build_open_tag(tag: &str, parsed: &ParsedTag, skip: &[&str]) -> String {
    let mut open = String::from("<");
    open.push_str(&tag[1..parsed.name_end]);
    for attr in &parsed.attrs {
        if skip.contains(&attr.name.as_str()) {
            continue;
        }
        open.push(' ');
        open.push_str(&tag[attr.attr_start..attr.attr_end]);
    }
    if parsed.self_closing {
        open.push_str(" /");
    }
    open.push('>');
    open
}

fn find_tag_end(document: &str, lt: usize) -> Option<usize> {
    let bytes = document.as_bytes();
    let mut i = lt + 1;
    let mut quote = None;
    while i < bytes.len() {
        let byte = bytes[i];
        match quote {
            Some(q) => {
                if byte == q {
                    quote = None;
                }
            }
            None => {
                if byte == b'"' || byte == b'\'' {
                    quote = Some(byte);
                } else if byte == b'>' {
                    return Some(i + 1);
                }
            }
        }
        i += 1;
    }
    None
}

fn find_raw_close(document: &str, start: usize, tag_name: &str) -> (usize, usize) {
    let bytes = document.as_bytes();
    let tag = tag_name.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let Some(relative) = document[i..].find('<') else {
            break;
        };
        let lt = i + relative;
        if lt + 2 + tag.len() <= bytes.len()
            && bytes[lt] == b'<'
            && bytes[lt + 1] == b'/'
            && bytes[lt + 2..lt + 2 + tag.len()].eq_ignore_ascii_case(tag)
        {
            let after = lt + 2 + tag.len();
            if after == bytes.len()
                || matches!(
                    bytes[after],
                    b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | 0x0c
                )
            {
                let close_end = document[after..]
                    .find('>')
                    .map(|end| after + end + 1)
                    .unwrap_or(bytes.len());
                return (lt, close_end);
            }
        }
        i = lt + 1;
    }
    (bytes.len(), bytes.len())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsTokenKind {
    Ident,
    String,
    Punct(char),
    Other,
}

struct JsToken {
    kind: JsTokenKind,
    start: usize,
    end: usize,
    content_start: usize,
    content_end: usize,
}

impl JsToken {
    fn plain(kind: JsTokenKind, start: usize, end: usize) -> Self {
        Self {
            kind,
            start,
            end,
            content_start: start,
            content_end: end,
        }
    }
}

fn skip_js_template(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'`' => return i + 1,
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => {
                i = skip_js_template_expression(bytes, i + 2);
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

fn skip_js_template_expression(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'\'' | b'"' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == quote {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'`' => i = skip_js_template(bytes, i + 1),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < bytes.len() {
                    i + 2
                } else {
                    bytes.len()
                };
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

fn scan_js_regex(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut in_class = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return None;
                }
                i += 2;
            }
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                return Some(i);
            }
            b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    None
}

fn tokenize_js(source: &str) -> Vec<JsToken> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut regex_allowed = true;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b'/' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
                continue;
            }
            if next == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < bytes.len() {
                    i + 2
                } else {
                    bytes.len()
                };
                continue;
            }
            if regex_allowed && let Some(end) = scan_js_regex(bytes, i) {
                tokens.push(JsToken::plain(JsTokenKind::Other, i, end));
                i = end;
                regex_allowed = false;
                continue;
            }
        }
        if byte == b'\'' || byte == b'"' {
            let quote = byte;
            let start = i;
            i += 1;
            let content_start = i;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == quote || bytes[i] == b'\n' || bytes[i] == b'\r' {
                    break;
                } else {
                    i += 1;
                }
            }
            let content_end = i;
            if i < bytes.len() && bytes[i] == quote {
                i += 1;
            }
            tokens.push(JsToken {
                kind: JsTokenKind::String,
                start,
                end: i,
                content_start,
                content_end,
            });
            regex_allowed = false;
            continue;
        }
        if byte == b'`' {
            let start = i;
            i = skip_js_template(bytes, i + 1);
            tokens.push(JsToken::plain(JsTokenKind::Other, start, i));
            regex_allowed = false;
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let word = &source[start..i];
            tokens.push(JsToken::plain(JsTokenKind::Ident, start, i));
            regex_allowed = matches!(
                word,
                "return"
                    | "case"
                    | "throw"
                    | "else"
                    | "do"
                    | "in"
                    | "of"
                    | "typeof"
                    | "void"
                    | "delete"
                    | "new"
                    | "yield"
                    | "await"
            );
            continue;
        }
        if byte.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            tokens.push(JsToken::plain(JsTokenKind::Other, start, i));
            regex_allowed = false;
            continue;
        }
        let ch = source[i..].chars().next().unwrap_or('?');
        let start = i;
        i += ch.len_utf8();
        if ch.is_ascii() {
            tokens.push(JsToken::plain(JsTokenKind::Punct(ch), start, i));
            regex_allowed = !matches!(ch, ')' | ']');
        } else {
            tokens.push(JsToken::plain(JsTokenKind::Other, start, i));
            regex_allowed = false;
        }
    }
    tokens
}

fn decode_js_string(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{0008}'),
            Some('f') => out.push('\u{000c}'),
            Some('v') => out.push('\u{000b}'),
            Some('0') => out.push('\0'),
            Some('\\') => out.push('\\'),
            Some('\'') => out.push('\''),
            Some('"') => out.push('"'),
            Some('`') => out.push('`'),
            Some('/') => out.push('/'),
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

fn ident_is(source: &str, token: &JsToken, word: &str) -> bool {
    token.kind == JsTokenKind::Ident && &source[token.start..token.end] == word
}

fn is_property_access(tokens: &[JsToken], index: usize) -> bool {
    index > 0 && tokens[index - 1].kind == JsTokenKind::Punct('.')
}

fn module_specifier_replacement(
    source: &str,
    token: &JsToken,
    current_path: &str,
    js_paths: &std::collections::BTreeSet<String>,
) -> Option<String> {
    if token.kind != JsTokenKind::String {
        return None;
    }
    let raw = &source[token.content_start..token.content_end];
    let specifier = decode_js_string(raw);
    if !(specifier.starts_with("./") || specifier.starts_with("../") || specifier.starts_with('/'))
    {
        return None;
    }
    let target = resolve_bundle_path(current_path, &specifier)?;
    if !js_paths.contains(&target) {
        return None;
    }
    Some(module_key(&target))
}

fn push_module_replacement(
    source: &str,
    tokens: &[JsToken],
    index: usize,
    current_path: &str,
    js_paths: &std::collections::BTreeSet<String>,
    seen: &mut std::collections::HashSet<usize>,
    replacements: &mut Vec<(usize, usize, String)>,
) {
    if !seen.insert(index) {
        return;
    }
    let token = &tokens[index];
    if let Some(key) = module_specifier_replacement(source, token, current_path, js_paths) {
        replacements.push((token.start, token.end, js_string_literal(&key)));
    }
}

fn rewrite_module_specifiers(
    source: &str,
    current_path: &str,
    js_paths: &std::collections::BTreeSet<String>,
) -> (String, bool) {
    let tokens = tokenize_js(source);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut i = 0;
    while i < tokens.len() {
        if ident_is(source, &tokens[i], "import")
            && !is_property_access(&tokens, i)
            && let Some(next) = tokens.get(i + 1)
        {
            if next.kind == JsTokenKind::String {
                push_module_replacement(
                    source,
                    &tokens,
                    i + 1,
                    current_path,
                    js_paths,
                    &mut seen,
                    &mut replacements,
                );
                i += 2;
                continue;
            }
            if next.kind == JsTokenKind::Punct('(') {
                if let Some(argument) = tokens.get(i + 2)
                    && argument.kind == JsTokenKind::String
                {
                    push_module_replacement(
                        source,
                        &tokens,
                        i + 2,
                        current_path,
                        js_paths,
                        &mut seen,
                        &mut replacements,
                    );
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            if next.kind != JsTokenKind::Punct('.') {
                let mut depth = 0usize;
                let mut j = i + 1;
                while j < tokens.len() {
                    let token = &tokens[j];
                    match token.kind {
                        JsTokenKind::Punct('{') => depth += 1,
                        JsTokenKind::Punct('}') => depth = depth.saturating_sub(1),
                        JsTokenKind::Punct(';') if depth == 0 => break,
                        JsTokenKind::Ident
                            if depth == 0
                                && ident_is(source, token, "from")
                                && !is_property_access(&tokens, j) =>
                        {
                            if let Some(specifier) = tokens.get(j + 1)
                                && specifier.kind == JsTokenKind::String
                            {
                                push_module_replacement(
                                    source,
                                    &tokens,
                                    j + 1,
                                    current_path,
                                    js_paths,
                                    &mut seen,
                                    &mut replacements,
                                );
                            }
                            j += 1;
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                i = j.max(i + 1);
                continue;
            }
        }
        if ident_is(source, &tokens[i], "export")
            && !is_property_access(&tokens, i)
            && let Some(next) = tokens.get(i + 1)
        {
            if next.kind == JsTokenKind::Punct('{') {
                let mut depth = 0usize;
                let mut j = i + 1;
                while j < tokens.len() {
                    match tokens[j].kind {
                        JsTokenKind::Punct('{') => depth += 1,
                        JsTokenKind::Punct('}') => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                j += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(from) = tokens.get(j)
                    && ident_is(source, from, "from")
                    && !is_property_access(&tokens, j)
                    && let Some(specifier) = tokens.get(j + 1)
                    && specifier.kind == JsTokenKind::String
                {
                    push_module_replacement(
                        source,
                        &tokens,
                        j + 1,
                        current_path,
                        js_paths,
                        &mut seen,
                        &mut replacements,
                    );
                }
            } else if next.kind == JsTokenKind::Punct('*') {
                let mut j = i + 2;
                while j < tokens.len() {
                    let token = &tokens[j];
                    if ident_is(source, token, "from") && !is_property_access(&tokens, j) {
                        if let Some(specifier) = tokens.get(j + 1)
                            && specifier.kind == JsTokenKind::String
                        {
                            push_module_replacement(
                                source,
                                &tokens,
                                j + 1,
                                current_path,
                                js_paths,
                                &mut seen,
                                &mut replacements,
                            );
                        }
                        break;
                    }
                    if token.kind == JsTokenKind::Punct(';') {
                        break;
                    }
                    j += 1;
                }
            }
        }
        i += 1;
    }
    if replacements.is_empty() {
        return (source.to_string(), false);
    }
    replacements.sort_by_key(|left| std::cmp::Reverse(left.0));
    let mut output = source.to_string();
    for (start, end, replacement) in replacements {
        output.replace_range(start..end, &replacement);
    }
    (output, true)
}

pub struct PluginRuntime {
    engine: Engine,
    modules: HashMap<String, Module>,
    pub(crate) sessions: HashMap<String, Arc<crate::plugin_session::Hub>>,
}
impl PluginRuntime {
    pub fn new() -> Result<Self, String> {
        let mut config = wasmtime::Config::new();
        config.consume_fuel(true);
        config.epoch_interruption(true);
        config.wasm_threads(false);
        let engine = Engine::new(&config).map_err(|e| e.to_string())?;
        Ok(Self {
            engine,
            modules: HashMap::new(),
            sessions: HashMap::new(),
        })
    }
    pub fn validate_module(&self, wasm: &[u8]) -> Result<(), String> {
        Module::new(&self.engine, wasm)
            .map(|_| ())
            .map_err(|e| format!("invalid plugin module: {e}"))
    }

    pub async fn reload(&mut self, store: &Store) -> Result<(), String> {
        let mut modules = HashMap::new();
        let mut sessions = HashMap::new();
        for record in store.plugin_records().await? {
            if record.status == "uninstalling" {
                continue;
            }
            match Module::new(&self.engine, &record.wasm) {
                Ok(module) => {
                    if record.enabled && record.manifest.has_permission("session") {
                        let hub = self
                            .sessions
                            .get(&record.id)
                            .filter(|hub| hub.sha256 == record.sha256)
                            .cloned()
                            .unwrap_or_else(|| {
                                Arc::new(crate::plugin_session::Hub::new(record.sha256))
                            });
                        sessions.insert(record.id.clone(), hub);
                    }
                    modules.insert(record.id, module);
                }
                Err(error) => {
                    eprintln!("plugin {} quarantined: {error}", record.id);
                    store.set_plugin_enabled(&record.id, false, "error").await?;
                }
            }
        }
        for (id, old) in std::mem::replace(&mut self.sessions, sessions) {
            if !self
                .sessions
                .get(&id)
                .is_some_and(|hub| Arc::ptr_eq(&old, hub))
            {
                old.close().await;
            }
        }
        self.modules = modules;
        Ok(())
    }
    pub fn spawn_epoch_ticker(&self) -> tokio::task::JoinHandle<()> {
        let engine = self.engine.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(std::time::Duration::from_millis(EPOCH_TICK_MS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                engine.increment_epoch();
            }
        })
    }

    /// Invoke one plugin event. `connect_fault` (when provided) records whether
    /// the plugin's host HTTP capability hit a CONNECTION-level transport error
    /// (the guest only ever sees an error string; this side channel keeps the
    /// typed `is_connect()` attribution for `provider.fetch`'s RelayError).
    /// `proxy_health` (when provided) is appended PER ACTUAL host HTTP send —
    /// reached response headers = true, connection fault / 407 = false — so
    /// generic hooks and discovery attribute health at the outbound boundary,
    /// never from the plugin's return value (a plugin that makes no HTTP call
    /// contributes nothing; a guest error after reached headers stays true).
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_module(
        &self,
        store: &Store,
        keys: &KeyStore,
        http: &reqwest::Client,
        record: &PluginRecord,
        wasm: &[u8],
        event: &str,
        payload: Value,
        admin: Option<AdminContext>,
    ) -> Result<Value, String> {
        let module = Module::new(&self.engine, wasm).map_err(|e| e.to_string())?;
        self.invoke_using_module(
            store, keys, http, record, module, event, payload, admin, None, None,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_tracked(
        &self,
        store: &Store,
        keys: &KeyStore,
        http: &reqwest::Client,
        record: &PluginRecord,
        event: &str,
        payload: Value,
        admin: Option<AdminContext>,
        connect_fault: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        proxy_health: Option<std::sync::Arc<std::sync::Mutex<Vec<bool>>>>,
    ) -> Result<Value, String> {
        let module = self
            .modules
            .get(&record.id)
            .ok_or_else(|| format!("plugin {} not loaded", record.id))?
            .clone();
        self.invoke_using_module(
            store,
            keys,
            http,
            record,
            module,
            event,
            payload,
            admin,
            connect_fault,
            proxy_health,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_using_module(
        &self,
        store: &Store,
        keys: &KeyStore,
        http: &reqwest::Client,
        record: &PluginRecord,
        module: Module,
        event: &str,
        payload: Value,
        admin: Option<AdminContext>,
        connect_fault: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        proxy_health: Option<std::sync::Arc<std::sync::Mutex<Vec<bool>>>>,
    ) -> Result<Value, String> {
        let manifest = record.manifest.clone();
        let config = record.config.clone();
        let plugin_id = record.id.clone();
        let entry = manifest.entry.clone();
        let timeout_ms = manifest.timeout_ms;
        let memory_bytes = (manifest.memory_mib as usize) * 1024 * 1024;
        let input = json!({"event": event, "payload": payload, "config": config});
        let input_bytes = serde_json::to_vec(&input).map_err(|e| e.to_string())?;
        if input_bytes.len() > MAX_IO_BYTES {
            return Err("plugin input exceeds 1 MiB".into());
        }
        let host = HostState {
            session: self
                .sessions
                .get(&plugin_id)
                .filter(|hub| hub.sha256 == record.sha256 && manifest.has_permission("session"))
                .cloned(),
            session_write: event == "http.rpc" && manifest.has_permission("rpc:write"),
            store: store.clone(),
            keys: keys.clone(),
            http: http.clone(),
            plugin_id,
            manifest,
            input: input_bytes,
            logs: Vec::new(),
            limits: wasmtime::StoreLimitsBuilder::new().build(),
            runtime: tokio::runtime::Handle::current(),
            admin,
            connect_fault,
            proxy_health,
        };
        let engine = self.engine.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
            let mut wasm_store = WasmStore::new(&engine, host);
            wasm_store.limiter(|state| &mut state.limits);
            let limits = wasmtime::StoreLimitsBuilder::new()
                .memory_size(memory_bytes)
                .instances(1)
                .tables(1)
                .memories(1)
                .build();
            wasm_store.data_mut().limits = limits;
            wasm_store
                .set_fuel(timeout_ms * FUEL_PER_MS)
                .map_err(|e| e.to_string())?;
            wasm_store.set_epoch_deadline((timeout_ms / EPOCH_TICK_MS).max(1) + 1);
            wasm_store.epoch_deadline_trap();
            let mut linker: Linker<HostState> = Linker::new(&engine);
            linker
                .func_wrap("env", "host_call", host_call)
                .map_err(|e| e.to_string())?;
            let instance = linker
                .instantiate(&mut wasm_store, &module)
                .map_err(|e| e.to_string())?;
            let memory = instance
                .get_export(&mut wasm_store, "memory")
                .and_then(Extern::into_memory)
                .ok_or("plugin must export memory")?;
            let alloc = instance
                .get_export(&mut wasm_store, "alloc")
                .and_then(Extern::into_func);
            let grow = instance
                .get_export(&mut wasm_store, "sepia_grow")
                .and_then(Extern::into_func);
            let input_ptr = write_input(&mut wasm_store, &memory, alloc.as_ref(), grow.as_ref())?;
            let handle = instance
                .get_export(&mut wasm_store, &entry)
                .and_then(Extern::into_func)
                .ok_or_else(|| format!("plugin export {entry} missing"))?;
            let typed = handle
                .typed::<(i32, i32), i64>(&wasm_store)
                .map_err(|e| format!("handle signature: {e}"))?;
            let input_len = wasm_store.data().input.len() as i32;
            let packed = typed
                .call(&mut wasm_store, (input_ptr, input_len))
                .map_err(|e| format!("plugin trapped: {e}"))?;
            let output_ptr = (packed >> 32) as usize;
            let output_len = (packed & 0xffff_ffff) as usize;
            if output_len > MAX_IO_BYTES {
                return Err("plugin output exceeds 1 MiB".into());
            }
            let data = memory.data(&wasm_store);
            let slice = data
                .get(output_ptr..output_ptr + output_len)
                .ok_or("plugin output out of bounds")?;
            let value: Value =
                serde_json::from_slice(slice).map_err(|e| format!("plugin output json: {e}"))?;
            for line in &wasm_store.data().logs {
                tracing_log(&wasm_store.data().plugin_id, line);
            }
            Ok(value)
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok(result)
    }
}
fn tracing_log(plugin_id: &str, line: &str) {
    eprintln!("[plugin {plugin_id}] {line}");
}
fn write_input(
    wasm_store: &mut WasmStore<HostState>,
    memory: &wasmtime::Memory,
    alloc: Option<&wasmtime::Func>,
    grow: Option<&wasmtime::Func>,
) -> Result<i32, String> {
    let input = wasm_store.data().input.clone();
    let len = input.len();
    let ptr = if let Some(alloc) = alloc {
        let typed = alloc
            .typed::<i32, i32>(&*wasm_store)
            .map_err(|e| format!("alloc signature: {e}"))?;
        typed
            .call(&mut *wasm_store, len as i32)
            .map_err(|e| format!("alloc trapped: {e}"))?
    } else {
        1024
    };
    let end = ptr as usize + len;
    let current = memory.data_size(&*wasm_store);
    if end > current {
        let needed_pages = (end - current).div_ceil(65536);
        if let Some(grow) = grow {
            let typed = grow
                .typed::<i32, i32>(&*wasm_store)
                .map_err(|e| format!("grow signature: {e}"))?;
            let previous = typed
                .call(&mut *wasm_store, needed_pages as i32)
                .map_err(|e| format!("grow trapped: {e}"))?;
            if previous < 0 {
                return Err("plugin memory growth failed".into());
            }
        }
        if end > memory.data_size(&*wasm_store) {
            return Err("plugin input does not fit in memory".into());
        }
    }
    let data = memory.data_mut(&mut *wasm_store);
    data[ptr as usize..end].copy_from_slice(&input);
    Ok(ptr)
}

struct HostState {
    session: Option<Arc<crate::plugin_session::Hub>>,
    session_write: bool,
    store: Store,
    keys: KeyStore,
    http: reqwest::Client,
    plugin_id: String,
    manifest: Manifest,
    input: Vec<u8>,
    logs: Vec<String>,
    limits: StoreLimits,
    runtime: tokio::runtime::Handle,
    admin: Option<AdminContext>,
    /// Set by `host_http` when the real send fails at connection level; shared
    /// with the caller so the typed attribution survives spawn_blocking.
    connect_fault: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Per-send proxy-health verdicts appended by `host_http` (see invoke_tracked).
    proxy_health: Option<std::sync::Arc<std::sync::Mutex<Vec<bool>>>>,
}
impl HostState {
    fn read_guest_string(
        caller: &mut Caller<'_, Self>,
        ptr: i32,
        len: i32,
    ) -> Result<String, String> {
        if len < 0 || len as usize > MAX_IO_BYTES {
            return Err("host_call payload too large".into());
        }
        let memory = caller
            .get_export("memory")
            .and_then(Extern::into_memory)
            .ok_or("memory missing")?;
        let data = memory.data(&*caller);
        let start = ptr as usize;
        let slice = data
            .get(start..start + len as usize)
            .ok_or("host_call payload out of bounds")?;
        String::from_utf8(slice.to_vec()).map_err(|e| e.to_string())
    }
    fn write_guest_bytes(caller: &mut Caller<'_, Self>, bytes: &[u8]) -> Result<i64, String> {
        if bytes.len() > MAX_IO_BYTES {
            return Err("host response exceeds 1 MiB".into());
        }
        let memory = caller
            .get_export("memory")
            .and_then(Extern::into_memory)
            .ok_or("memory missing")?;
        let alloc = caller.get_export("alloc").and_then(Extern::into_func);
        let ptr = if let Some(alloc) = alloc {
            let typed = alloc
                .typed::<i32, i32>(&*caller)
                .map_err(|e| e.to_string())?;
            typed
                .call(&mut *caller, bytes.len() as i32)
                .map_err(|e| e.to_string())?
        } else {
            let data_len = memory.data(&*caller).len();
            (data_len - bytes.len() - 16) as i32
        };
        let end = ptr as usize + bytes.len();
        let current = memory.data_size(&*caller);
        if end > current {
            let needed_pages = (end - current).div_ceil(65536);
            if let Some(grow) = caller.get_export("sepia_grow").and_then(Extern::into_func) {
                let typed = grow
                    .typed::<i32, i32>(&*caller)
                    .map_err(|e| e.to_string())?;
                let previous = typed
                    .call(&mut *caller, needed_pages as i32)
                    .map_err(|e| e.to_string())?;
                if previous < 0 {
                    return Err("plugin memory growth failed".into());
                }
            }
            if end > memory.data_size(&*caller) {
                return Err("host response does not fit".into());
            }
        }
        let data = memory.data_mut(&mut *caller);
        data[ptr as usize..end].copy_from_slice(bytes);
        Ok(((ptr as i64) << 32) | bytes.len() as i64)
    }
}

fn host_call(mut caller: Caller<'_, HostState>, ptr: i32, len: i32) -> i64 {
    let request = match HostState::read_guest_string(&mut caller, ptr, len) {
        Ok(text) => text,
        Err(error) => return error_response(&mut caller, &error),
    };
    let request: Value = match serde_json::from_str(&request) {
        Ok(value) => value,
        Err(error) => return error_response(&mut caller, &error.to_string()),
    };
    let capability = request
        .get("capability")
        .and_then(Value::as_str)
        .unwrap_or("");
    let payload = request.get("payload").cloned().unwrap_or(json!({}));
    let state = caller.data();
    let store = state.store.clone();
    let keys = state.keys.clone();
    let http = state.http.clone();
    let plugin_id = state.plugin_id.clone();
    let manifest = state.manifest.clone();
    let handle = state.runtime.clone();
    let connect_fault = state.connect_fault.clone();
    let proxy_health = state.proxy_health.clone();
    let outcome = if capability.starts_with("session.") {
        match &state.session {
            Some(hub) => handle.block_on(hub.capability(
                &store,
                &keys,
                &plugin_id,
                capability,
                payload,
                state.session_write,
            )),
            None => Err("permission session not granted or plugin inactive".into()),
        }
    } else if capability == "admin.request" {
        let admin = state.admin.clone();
        handle.block_on(host_admin(admin, &manifest, payload))
    } else {
        handle.block_on(dispatch_capability(
            &store,
            &keys,
            &http,
            &plugin_id,
            &manifest,
            capability,
            payload,
            connect_fault.as_deref(),
            proxy_health.as_deref(),
        ))
    };
    let response = match outcome {
        Ok(value) => json!({"ok": true, "result": value}),
        Err(error) => json!({"ok": false, "error": error}),
    };
    let bytes = serde_json::to_vec(&response).unwrap_or_default();
    match HostState::write_guest_bytes(&mut caller, &bytes) {
        Ok(packed) => packed,
        Err(error) => error_response(&mut caller, &error),
    }
}
fn error_response(caller: &mut Caller<'_, HostState>, error: &str) -> i64 {
    let bytes = serde_json::to_vec(&json!({"ok": false, "error": error})).unwrap_or_default();
    HostState::write_guest_bytes(caller, &bytes).unwrap_or(0)
}

// The capability dispatcher carries the full host context (store/keys/http/
// manifest) plus the optional connect-fault side channel; grouping them into a
// struct would churn every arm for no behavioral gain.
#[allow(clippy::too_many_arguments)]
async fn dispatch_capability(
    store: &Store,
    keys: &KeyStore,
    http: &reqwest::Client,
    plugin_id: &str,
    manifest: &Manifest,
    capability: &str,
    payload: Value,
    connect_fault: Option<&std::sync::atomic::AtomicBool>,
    proxy_health: Option<&std::sync::Mutex<Vec<bool>>>,
) -> Result<Value, String> {
    let required = match capability {
        "kv.get" | "kv.set" | "kv.delete" | "kv.keys" => "kv",
        "secret.get" | "secret.set" | "secret.delete" => "secret",
        "http.request" => "http",
        "log.write" => "log",
        _ => return Err(format!("unknown capability {capability}")),
    };
    if !manifest.has_permission(required) {
        return Err(format!("permission {required} not granted"));
    }
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if required == "secret" && key.starts_with("session:") {
        return Err("reserved session credential".into());
    }
    match capability {
        "kv.get" => Ok(json!({ "value": store.plugin_kv_get(plugin_id, &key).await? })),
        "kv.set" => {
            // Store the value verbatim: strings raw (matching kv.get, which
            // returns a raw string), non-strings as compact JSON. Using
            // Value::to_string() here would JSON-quote strings ("\"1\""),
            // breaking numeric counters and round-trips.
            let value = match payload.get("value") {
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            store.plugin_kv_set(plugin_id, &key, &value).await?;
            Ok(json!({}))
        }
        "kv.delete" => {
            store.plugin_kv_delete(plugin_id, &key).await?;
            Ok(json!({}))
        }
        "kv.keys" => Ok(json!({ "keys": store.plugin_kv_keys(plugin_id).await? })),
        "secret.get" => {
            let value = match store.plugin_secret_get(plugin_id, &key).await? {
                Some((nonce, ciphertext)) => Some(keys.decrypt(&nonce, &ciphertext)?.to_string()),
                None => None,
            };
            Ok(json!({ "value": value }))
        }
        "secret.set" => {
            let value = payload
                .get("value")
                .and_then(Value::as_str)
                .ok_or("secret value required")?;
            let (nonce, ciphertext) = keys.encrypt(value)?;
            store
                .plugin_secret_set(plugin_id, &key, &nonce, &ciphertext)
                .await?;
            Ok(json!({}))
        }
        "secret.delete" => {
            store.plugin_secret_delete(plugin_id, &key).await?;
            Ok(json!({}))
        }
        "log.write" => {
            let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
            eprintln!("[plugin {plugin_id}] {message}");
            Ok(json!({}))
        }
        "http.request" => host_http(http, manifest, payload, connect_fault, proxy_health).await,
        _ => Err(format!("unknown capability {capability}")),
    }
}
async fn host_http(
    http: &reqwest::Client,
    manifest: &Manifest,
    payload: Value,
    connect_fault: Option<&std::sync::atomic::AtomicBool>,
    proxy_health: Option<&std::sync::Mutex<Vec<bool>>>,
) -> Result<Value, String> {
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .ok_or("http url required")?;
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    let origin = format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or(""),
        parsed.port().map(|p| format!(":{p}")).unwrap_or_default()
    );
    if !manifest
        .http_origins
        .iter()
        .any(|allowed| allowed.trim_end_matches('/') == origin)
    {
        return Err(format!("origin {origin} not in http_origins"));
    }
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_uppercase();
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut builder = http.request(method, url);
    if let Some(headers) = payload.get("headers").and_then(Value::as_object) {
        for (name, value) in headers {
            if let Some(value) = value.as_str() {
                builder = builder.header(name.as_str(), value);
            }
        }
    }
    if let Some(body) = payload.get("body") {
        let text = match body {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if text.len() > MAX_IO_BYTES {
            return Err("http body exceeds 1 MiB".into());
        }
        builder = builder.body(text);
    }
    let response = builder
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| {
            // Keep the typed connection-level attribution for the caller's
            // proxy health: the guest only sees the string below.
            if e.is_connect() {
                if let Some(flag) = connect_fault {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if let Some(verdicts) = proxy_health {
                    verdicts.lock().unwrap().push(false);
                }
            }
            // A non-connect error (timeout/decode) means the proxy already
            // forwarded: neutral — no verdict, never charge a healthy entry.
            format!("http request failed: {e}")
        })?;
    if let Some(verdicts) = proxy_health {
        // Headers arrived: the entry served this send. A 407 is the proxy's
        // own refusal and charges it; any other reached response clears.
        verdicts
            .lock()
            .unwrap()
            .push(response.status().as_u16() != 407);
    }
    let status = response.status().as_u16();
    let mut headers = serde_json::Map::new();
    for (name, value) in response.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_string(), json!(text));
        }
    }
    let bytes = read_host_response(response, "http response exceeds 1 MiB").await?;
    let body = String::from_utf8_lossy(&bytes).to_string();
    Ok(json!({"status": status, "headers": headers, "body": body}))
}

/// Session credentials threaded from an admin-authenticated RPC invocation so a
/// plugin holding the `admin` permission can call the gateway management API
/// on behalf of the invoking administrator. Never available to non-RPC events.
#[derive(Clone)]
pub struct AdminContext {
    pub base_url: String,
    pub cookie: String,
}

async fn host_admin(
    admin: Option<AdminContext>,
    manifest: &Manifest,
    payload: Value,
) -> Result<Value, String> {
    if !manifest.has_permission("admin") {
        return Err("permission admin not granted".into());
    }
    let admin = admin.ok_or("admin.request requires an admin session")?;
    static ADMIN_HTTP: std::sync::LazyLock<Result<reqwest::Client, String>> =
        std::sync::LazyLock::new(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())
        });
    let http = ADMIN_HTTP.as_ref().map_err(Clone::clone)?;
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or("admin path required")?;
    if !path.starts_with('/')
        || path[1..]
            .split('/')
            .any(|segment| segment.is_empty() || segment.chars().all(|character| character == '.'))
        || path.contains(['\\', '%', '?', '#'])
        || path.chars().any(char::is_control)
    {
        return Err("invalid admin path".into());
    }
    let resource = path.strip_prefix("/api/v1").unwrap_or(path);
    if resource == "/auth/totp"
        || resource.starts_with("/auth/totp/")
        || (resource.starts_with("/keys/") && resource.ends_with("/copy"))
    {
        return Err("key copy and authenticator setup are console-only".into());
    }
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("POST")
        .to_uppercase();
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let url = format!("{}{}", admin.base_url.trim_end_matches('/'), path);
    let mut builder = http
        .request(method, &url)
        .header("cookie", &admin.cookie)
        .header("origin", &admin.base_url)
        .timeout(std::time::Duration::from_secs(30));
    if let Some(body) = payload.get("body") {
        let text = match body {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if text.len() > MAX_IO_BYTES {
            return Err("admin body exceeds 1 MiB".into());
        }
        builder = builder
            .header("content-type", "application/json")
            .body(text);
    }
    let response = builder
        .send()
        .await
        .map_err(|e| format!("admin request failed: {e}"))?;
    let status = response.status().as_u16();
    let bytes = read_host_response(response, "admin response exceeds 1 MiB").await?;
    let body = String::from_utf8_lossy(&bytes).to_string();
    Ok(json!({"status": status, "body": body}))
}

async fn read_host_response(
    mut response: reqwest::Response,
    error: &str,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_IO_BYTES as u64)
    {
        return Err(error.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if chunk.len() > MAX_IO_BYTES - bytes.len() {
            return Err(error.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Shared, swappable runtime handle stored in AppState.
pub type SharedRuntime = Arc<tokio::sync::RwLock<PluginRuntime>>;
pub fn shared(runtime: PluginRuntime) -> SharedRuntime {
    Arc::new(tokio::sync::RwLock::new(runtime))
}

/// Enabled plugin records subscribing to an event, ordered by priority.
pub async fn subscribers(store: &Store, event: &str) -> Vec<PluginRecord> {
    let mut records: Vec<PluginRecord> = store
        .plugin_records()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|record| record.enabled && record.manifest.has_event(event))
        .collect();
    records.sort_by_key(|record| record.manifest.priority);
    records
}

/// Generic plugin hooks (relay rewrites, completion observation, migration,
/// RPC) have no provider binding: their host HTTP capability uses the
/// gateway-level default pool. Plugin host HTTP never follows redirects,
/// matching the direct `state.http()` contract it replaces.
pub async fn host_http_client(state: &crate::server::AppState) -> crate::proxy::Selection {
    let snapshot = state.snapshots.get();
    state
        .proxies
        .select_default(
            &state.store,
            &state.keys,
            snapshot.proxy_pool_enabled,
            snapshot.connect_timeout_seconds,
            false,
            state.http(),
        )
        .await
}

/// One generic-hook invocation with proxy-health attribution. The connect
/// side channel keeps typed `is_connect()` across the guest string boundary:
/// a connect fault (or an Err while one was flagged) charges the entry; any
/// other outcome with a pool entry proves the proxy forwarded, so success
/// clears the streak. Direct selections record nothing.
#[allow(clippy::too_many_arguments)] // Same shape as invoke_tracked plus the caller's selection.
pub async fn invoke_with_selection(
    state: &crate::server::AppState,
    runtime: &PluginRuntime,
    selection: &crate::proxy::Selection,
    record: &PluginRecord,
    event: &str,
    payload: Value,
    admin: Option<AdminContext>,
) -> Result<Value, String> {
    let verdicts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = std::time::Instant::now();
    let result = runtime
        .invoke_tracked(
            &state.store,
            &state.keys,
            &selection.client,
            record,
            event,
            payload,
            admin,
            None,
            Some(verdicts.clone()),
        )
        .await;
    if selection.entry_id.is_some() {
        // Snapshot the per-send verdicts (no lock held across await): record
        // every actual send in order; no HTTP call contributes nothing. The
        // plugin's own return value never supplies attribution.
        let outcomes = verdicts.lock().unwrap().clone();
        for healthy in outcomes {
            state
                .proxies
                .record(
                    &state.store,
                    selection,
                    healthy,
                    started.elapsed().as_millis() as i64,
                    "plugin host http connection failed",
                )
                .await;
        }
    }
    result
}

/// Rewrite hooks fail closed: a plugin error aborts the request. The first
/// plugin returning `{"request": {...}}` / `{"response": {...}}` wins.
pub async fn rewrite_request(
    state: &crate::server::AppState,
    request: &crate::protocol::ChatRequest,
) -> Result<crate::protocol::ChatRequest, String> {
    let records = subscribers(&state.store, "relay.request.before_route").await;
    if records.is_empty() {
        return Ok(request.clone());
    }
    let mut current = request.clone();
    let runtime = state.plugins.read().await;
    let selection = host_http_client(state).await;
    for record in records {
        let payload = request_json(&current);
        let output = invoke_with_selection(
            state,
            &runtime,
            &selection,
            &record,
            "relay.request.before_route",
            json!({"request": payload}),
            None,
        )
        .await
        .map_err(|error| format!("plugin {}: {error}", record.id))?;
        if let Some(value) = output.get("request") {
            current = apply_request(&current, value)?;
        }
    }
    Ok(current)
}

/// Route filter/strategy hooks may exclude or reorder candidates. Exclusions
/// fail closed; an empty result keeps the original candidates (fail open).
pub async fn filter_candidates(
    state: &crate::server::AppState,
    model: &str,
    candidates: &[(i64, String)],
) -> Result<Vec<(i64, String)>, String> {
    let mut current = candidates.to_vec();
    // No subscribers ⇒ no plugin host HTTP is needed. Resolving the gateway
    // default pool here would advance its round-robin cursor on EVERY request
    // even when no plugin runs, starving the provider-bound rotation.
    let filter_subs = subscribers(&state.store, "relay.route.filter").await;
    let strategy_subs = subscribers(&state.store, "relay.strategy").await;
    if filter_subs.is_empty() && strategy_subs.is_empty() {
        return Ok(current);
    }
    let runtime = state.plugins.read().await;
    let selection = host_http_client(state).await;
    for (event, records) in [
        ("relay.route.filter", filter_subs),
        ("relay.strategy", strategy_subs),
    ] {
        for record in records {
            let payload = json!({
                "model": model,
                "candidates": current
                    .iter()
                    .map(|(provider_id, model)| json!({"provider_id": provider_id, "model": model}))
                    .collect::<Vec<_>>(),
            });
            let output =
                invoke_with_selection(state, &runtime, &selection, &record, event, payload, None)
                    .await
                    .map_err(|error| format!("plugin {}: {error}", record.id))?;
            if let Some(excluded) = output.get("exclude_channel_ids").and_then(Value::as_array) {
                let excluded: Vec<i64> = excluded.iter().filter_map(Value::as_i64).collect();
                current.retain(|(provider_id, _)| !excluded.contains(provider_id));
            }
            if let Some(ordered) = output.get("candidates").and_then(Value::as_array) {
                let mut reordered = Vec::new();
                for entry in ordered {
                    let provider_id = entry.get("provider_id").and_then(Value::as_i64);
                    let model = entry.get("model").and_then(Value::as_str);
                    if let (Some(provider_id), Some(model)) = (provider_id, model)
                        && let Some(found) = current
                            .iter()
                            .find(|(id, name)| *id == provider_id && name == model)
                    {
                        reordered.push(found.clone());
                    }
                }
                if !reordered.is_empty() {
                    current = reordered;
                }
            }
        }
    }
    if current.is_empty() {
        return Ok(candidates.to_vec());
    }
    Ok(current)
}

/// Upstream rewrite hooks adjust outbound headers/body. Sensitive headers are
/// never exposed to plugins nor writable by them.
pub async fn rewrite_upstream(
    state: &crate::server::AppState,
    provider: &crate::Provider,
    model: &str,
    body: &Value,
    headers: &[(String, String)],
) -> Result<(Value, Vec<(String, String)>), String> {
    let records = subscribers(&state.store, "relay.request.before_upstream").await;
    if records.is_empty() {
        return Ok((body.clone(), headers.to_vec()));
    }
    let mut current_body = body.clone();
    let mut current_headers = headers.to_vec();
    let runtime = state.plugins.read().await;
    let selection = host_http_client(state).await;
    for record in records {
        let visible_headers: Vec<Value> = current_headers
            .iter()
            .filter(|(name, _)| !is_sensitive_header(name))
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        let output = invoke_with_selection(
            state,
            &runtime,
            &selection,
            &record,
            "relay.request.before_upstream",
            json!({
                "provider": {"id": provider.id, "name": provider.name, "protocol": provider.protocol.as_str()},
                "model": model,
                "body": current_body,
                "headers": visible_headers,
            }),
            None,
        )
        .await
        .map_err(|error| format!("plugin {}: {error}", record.id))?;
        if let Some(value) = output.get("body") {
            current_body = value.clone();
        }
        if let Some(values) = output.get("headers").and_then(Value::as_array) {
            for entry in values {
                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                let value = entry.get("value").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() || is_sensitive_header(name) || !writable_header(name) {
                    continue;
                }
                current_headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
                current_headers.push((name.to_string(), value.to_string()));
            }
        }
    }
    Ok((current_body, current_headers))
}
fn is_sensitive_header(name: &str) -> bool {
    crate::rewrite::is_sensitive_header(name)
}
fn writable_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("x-")
        || lower == "content-type"
        || lower == "accept"
        || lower == "user-agent"
        || lower == "origin"
        || lower == "referer"
}

/// Non-streaming response rewrite. The first plugin returning `{"response":
/// {...}}` wins; errors fail closed.
pub async fn rewrite_response(
    state: &crate::server::AppState,
    model: &str,
    response: &Value,
) -> Result<Value, String> {
    let records = subscribers(&state.store, "relay.response.before_send").await;
    if records.is_empty() {
        return Ok(response.clone());
    }
    let mut current = response.clone();
    let runtime = state.plugins.read().await;
    let selection = host_http_client(state).await;
    for record in records {
        let output = invoke_with_selection(
            state,
            &runtime,
            &selection,
            &record,
            "relay.response.before_send",
            json!({"model": model, "response": current}),
            None,
        )
        .await
        .map_err(|error| format!("plugin {}: {error}", record.id))?;
        if let Some(value) = output.get("response") {
            current = value.clone();
        }
    }
    Ok(current)
}

/// Completion observation is fire-and-forget and never affects the request.
pub fn observe_completion(state: &crate::server::AppState, payload: Value) {
    let state = state.clone();
    let activity = state.maintenance().track();
    tokio::spawn(async move {
        let _activity = activity;
        let records = subscribers(&state.store, "relay.completed").await;
        if records.is_empty() {
            return;
        }
        let runtime = state.plugins.read().await;
        let selection = host_http_client(&state).await;
        for record in records {
            let _ = invoke_with_selection(
                &state,
                &runtime,
                &selection,
                &record,
                "relay.completed",
                payload.clone(),
                None,
            )
            .await;
        }
    });
}

pub fn request_json(request: &crate::protocol::ChatRequest) -> Value {
    json!({
        "model": request.model,
        "system": request.system,
        "max_tokens": request.max_tokens,
        "temperature": request.temperature,
        "top_p": request.top_p,
        "stop": request.stop,
        "stream": request.stream,
        "messages": request.messages.iter().map(|message| {
            json!({"role": role_name(message.role), "text": message.text})
        }).collect::<Vec<_>>(),
        "passthrough": request.passthrough,
    })
}
fn role_name(role: crate::protocol::Role) -> &'static str {
    match role {
        crate::protocol::Role::System => "system",
        crate::protocol::Role::User => "user",
        crate::protocol::Role::Assistant => "assistant",
        crate::protocol::Role::Tool => "tool",
    }
}
pub fn apply_request(
    base: &crate::protocol::ChatRequest,
    value: &Value,
) -> Result<crate::protocol::ChatRequest, String> {
    let mut request = base.clone();
    if let Some(model) = value.get("model").and_then(Value::as_str) {
        request.model = model.to_string();
    }
    if let Some(system) = value.get("system") {
        request.system = system.as_str().map(str::to_string);
    }
    if let Some(max_tokens) = value.get("max_tokens").and_then(Value::as_u64) {
        request.max_tokens = Some(max_tokens as u32);
    }
    if let Some(temperature) = value.get("temperature").and_then(Value::as_f64) {
        request.temperature = Some(temperature);
    }
    if let Some(top_p) = value.get("top_p").and_then(Value::as_f64) {
        request.top_p = Some(top_p);
    }
    if let Some(stop) = value.get("stop").and_then(Value::as_array) {
        request.stop = stop
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    if let Some(stream) = value.get("stream").and_then(Value::as_bool) {
        request.stream = stream;
    }
    if let Some(passthrough) = value.get("passthrough").and_then(Value::as_object) {
        for (key, value) in passthrough {
            request.passthrough.insert(key.clone(), value.clone());
        }
    }
    if let Some(messages) = value.get("messages").and_then(Value::as_array) {
        let mut rebuilt = Vec::new();
        for message in messages {
            let role = match message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user")
            {
                "system" => crate::protocol::Role::System,
                "assistant" => crate::protocol::Role::Assistant,
                "tool" => crate::protocol::Role::Tool,
                _ => crate::protocol::Role::User,
            };
            let text = message
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            rebuilt.push(crate::protocol::Message::new(role, text));
        }
        if !rebuilt.is_empty() {
            request.messages = rebuilt;
        }
    }
    Ok(request)
}

/// A provider backed by a plugin delegates model discovery to that plugin's
/// `provider.models` event. The plugin receives the provider descriptor and the
/// decrypted upstream secret; it returns `{"models": [...]}`.
pub async fn provider_models(
    state: &crate::server::AppState,
    provider: &crate::Provider,
    secret: &str,
    selection: &crate::proxy::Selection,
) -> (Result<Vec<String>, String>, Option<bool>) {
    // The caller selects the provider's proxy ONCE and records the returned
    // health verdict, so attribution matches the entry that actually served.
    let connect_fault = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let verdicts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let result = async {
        let plugin_id = provider
            .plugin_id
            .clone()
            .ok_or("provider is not plugin-backed")?;
        let record = state
            .store
            .plugin(&plugin_id)
            .await?
            .ok_or_else(|| format!("plugin {plugin_id} not found"))?;
        if !record.enabled {
            return Err(format!("plugin {plugin_id} is disabled"));
        }
        if !record.manifest.has_event("provider.models") {
            return Err(format!(
                "plugin {plugin_id} does not handle provider.models"
            ));
        }
        let runtime = state.plugins.read().await;
        if record.manifest.has_permission("session")
            && crate::relay::outbound_protocol(provider) == crate::protocol::Protocol::Gemini
        {
            return Err("unsupported session protocol".into());
        }
        let output = runtime
            .invoke_tracked(
                &state.store,
                &state.keys,
                &selection.client,
                &record,
                "provider.models",
                json!({
                    "provider": provider_descriptor(provider),
                    "secret": secret,
                }),
                None,
                Some(connect_fault.clone()),
                Some(verdicts.clone()),
            )
            .await
            .map_err(|error| format!("plugin {}: {error}", record.id))?;
        if record.manifest.has_permission("session") {
            let hub = runtime
                .sessions
                .get(&plugin_id)
                .cloned()
                .ok_or("session plugin inactive")?;
            drop(runtime);
            let id = session_target(&output)?;
            let response = hub
                .request(
                    id,
                    None,
                    None,
                    &[],
                    std::time::Duration::from_secs(10),
                    false,
                )
                .await?;
            if !response.status().is_success() {
                return Err(format!("session catalog HTTP {}", response.status()));
            }
            let bytes = read_host_response(response, "session catalog exceeds 1 MiB").await?;
            let catalog: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid session model list")?;
            let models: Vec<String> = catalog["data"]
                .as_array()
                .ok_or("invalid session model list")?
                .iter()
                .filter_map(|entry| entry["id"].as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
            if models.is_empty() {
                return Err("session returned no models".into());
            }
            return Ok(models);
        }
        let models = output
            .get("models")
            .and_then(Value::as_array)
            .ok_or("plugin returned no models")?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        if models.is_empty() {
            return Err("plugin returned no models".into());
        }
        Ok(models)
    }
    .await;
    // Aggregate the per-send verdicts: failure dominates, success beats
    // neutral, and no HTTP call at all yields None (never fabricate health
    // from the plugin's return value).
    let health = if selection.entry_id.is_none() {
        None
    } else {
        let verdicts = verdicts.lock().unwrap();
        if verdicts.iter().any(|healthy| !healthy) {
            Some(false)
        } else if verdicts.iter().any(|healthy| *healthy) {
            Some(true)
        } else {
            None
        }
    };
    (result, health)
}

/// A plugin-backed provider produces the raw upstream-protocol response through
/// its `provider.fetch` event. The returned bytes are decoded by the normal
/// protocol pipeline so streaming/failover/observability stay consistent.
#[allow(clippy::too_many_arguments)] // One plugin fetch: target, credentials, request, effective model, protocol, rewrite rules, merged headers, caller-selected proxy client.
pub async fn provider_fetch(
    state: &crate::server::AppState,
    provider: &crate::Provider,
    secret: &str,
    request: &crate::protocol::ChatRequest,
    model: &str,
    protocol: crate::protocol::Protocol,
    rewrite: &crate::rewrite::RewriteConfig,
    headers: &[(String, String)],
    final_body: Option<Value>,
    selection: &crate::proxy::Selection,
) -> Result<reqwest::Response, crate::relay::RelayError> {
    // The guest surfaces host HTTP failures as strings; this flag carries the
    // typed connection-level attribution back so the caller can charge the
    // proxy entry (and skip the upstream key cooldown) exactly as for HTTP legs.
    let connect_fault = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let plugin_error = |message: String| crate::relay::RelayError {
        message,
        proxy_fault: connect_fault.load(std::sync::atomic::Ordering::SeqCst),
        session_unavailable: false,
    };
    let plugin_id = provider
        .plugin_id
        .clone()
        .ok_or_else(|| plugin_error("provider is not plugin-backed".into()))?;
    let record = state
        .store
        .plugin(&plugin_id)
        .await
        .map_err(plugin_error)?
        .ok_or_else(|| plugin_error(format!("plugin {plugin_id} not found")))?;
    if !record.enabled {
        return Err(plugin_error(format!("plugin {plugin_id} is disabled")));
    }
    if !record.manifest.has_event("provider.fetch") {
        return Err(plugin_error(format!(
            "plugin {plugin_id} does not handle provider.fetch"
        )));
    }
    let runtime = state.plugins.read().await;
    if record.manifest.has_permission("session") {
        // The guest selects a connection using bounded metadata. Never copy
        // prompts, images or response chunks through the guest's JSON ABI.
        let output = runtime
            .invoke_tracked(
                &state.store,
                &state.keys,
                &selection.client,
                &record,
                "provider.fetch",
                json!({"provider":provider_descriptor(provider), "secret":secret,
            "model":model, "protocol":protocol_label(protocol), "stream":request.stream}),
                None,
                None,
                None,
            )
            .await
            .map_err(plugin_error)?;
        let hub = runtime
            .sessions
            .get(&plugin_id)
            .cloned()
            .ok_or_else(|| plugin_error("session plugin inactive".into()))?;
        drop(runtime);
        let id = session_target(&output).map_err(plugin_error)?;
        let body = match final_body {
            Some(body) => body,
            None => {
                let mut body = crate::protocol::encode_request(protocol, request, &request.model)
                    .map_err(plugin_error)?;
                crate::rewrite::apply_params(&mut body, rewrite, protocol);
                body
            }
        };
        let budget =
            std::time::Duration::from_secs(state.snapshots.get().first_byte_timeout_seconds);
        return hub
            .request(
                id,
                Some(protocol),
                Some(body),
                headers,
                budget,
                request.stream,
            )
            .await
            .map_err(|message| crate::relay::RelayError {
                session_unavailable: true,
                ..crate::relay::RelayError::upstream(message)
            });
    }
    // Reuse the caller's selection; only actual host sends may change health.
    let verdicts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = std::time::Instant::now();
    let result = runtime
        .invoke_tracked(
            &state.store,
            &state.keys,
            &selection.client,
            &record,
            "provider.fetch",
            provider_fetch_payload(
                ProviderFetchTarget {
                    provider,
                    secret,
                    model,
                    protocol,
                },
                request,
                rewrite,
                headers,
                final_body,
            )
            .map_err(plugin_error)?,
            None,
            Some(connect_fault.clone()),
            Some(verdicts.clone()),
        )
        .await;
    if selection.entry_id.is_some() {
        let outcomes = verdicts.lock().unwrap().clone();
        for healthy in outcomes {
            state
                .proxies
                .record(
                    &state.store,
                    selection,
                    healthy,
                    started.elapsed().as_millis() as i64,
                    "plugin host http connection failed",
                )
                .await;
        }
    }
    let output = result.map_err(|error| plugin_error(format!("plugin {}: {error}", record.id)))?;
    let status = output.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
    let body = match output.get("body") {
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => "{}".to_string(),
    };
    let mut builder = axum::http::Response::builder().status(status);
    if let Some(headers) = output.get("headers").and_then(Value::as_object) {
        for (name, value) in headers {
            if let Some(value) = value.as_str() {
                builder = builder.header(name.as_str(), value);
            }
        }
    }
    builder = builder.header("content-type", "application/json");
    builder
        .body(body)
        .map(reqwest::Response::from)
        .map_err(|error| plugin_error(format!("plugin response: {error}")))
}

fn session_target(output: &Value) -> Result<&str, String> {
    output["session"].as_str().ok_or_else(|| {
        output["error"]
            .as_str()
            .unwrap_or("session not selected")
            .to_owned()
    })
}

struct ProviderFetchTarget<'a> {
    provider: &'a crate::Provider,
    secret: &'a str,
    model: &'a str,
    protocol: crate::protocol::Protocol,
}

/// The provider's legacy shared request includes the final upstream hook body,
/// decoded using the selected wire protocol. Guests need no new body field to
/// observe rewrites. Probe/direct callers without a final body retain shared
/// parameter rewriting; neither path re-applies effective model rules.
/// Headers carry the merged outbound headers for guests that forward them.
fn provider_fetch_payload(
    target: ProviderFetchTarget<'_>,
    request: &crate::protocol::ChatRequest,
    rewrite: &crate::rewrite::RewriteConfig,
    headers: &[(String, String)],
    final_body: Option<Value>,
) -> Result<Value, String> {
    let ProviderFetchTarget {
        provider,
        secret,
        model,
        protocol,
    } = target;
    let rewritten = if let Some(body) = final_body {
        let mut decoded = if protocol == crate::protocol::Protocol::OpenAIResponses {
            // The Responses frontend decoder separates response lifecycle
            // metadata. Provider passthrough must also retain final custom
            // parameters, including ones introduced by an upstream hook.
            let (mut decoded, context) = crate::responses::decode_request_with_context(body)?;
            if let Value::Object(fields) = context.original {
                decoded
                    .passthrough
                    .extend(fields.into_iter().filter(|(key, _)| {
                        !matches!(
                            key.as_str(),
                            "model"
                                | "input"
                                | "instructions"
                                | "max_output_tokens"
                                | "temperature"
                                | "top_p"
                                | "stream"
                                | "tools"
                                | "tool_choice"
                        )
                    }));
            }
            decoded
        } else {
            crate::protocol::decode_request(
                protocol,
                body,
                (protocol == crate::protocol::Protocol::Gemini).then_some(model),
            )?
        };
        if protocol == crate::protocol::Protocol::Gemini {
            // Gemini carries streaming in the path, not its JSON body.
            decoded.stream = request.stream;
        }
        decoded
    } else {
        let mut rewritten = request.clone();
        crate::rewrite::apply_shared_params(&mut rewritten, rewrite);
        // The caller already computed this from the original candidate model.
        rewritten.model = model.to_owned();
        rewritten
    };
    Ok(json!({
        "provider": provider_descriptor(provider),
        "secret": secret,
        "model": rewritten.model,
        "protocol": protocol_label(protocol),
        "stream": rewritten.stream,
        "request": request_json(&rewritten),
        "headers": headers
            .iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect::<Vec<_>>(),
    }))
}

fn provider_descriptor(provider: &crate::Provider) -> Value {
    json!({
        "id": provider.id,
        "name": provider.name,
        "protocol": provider.protocol.as_str(),
        "endpoint": provider.endpoint,
        "models": provider.models,
    })
}
fn protocol_label(protocol: crate::protocol::Protocol) -> &'static str {
    match protocol {
        crate::protocol::Protocol::OpenAI => "openai",
        crate::protocol::Protocol::Anthropic => "anthropic",
        crate::protocol::Protocol::Gemini => "gemini",
        crate::protocol::Protocol::OpenAIResponses => "openai-responses",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manifest_validation_rejects_bad_ids_and_permissions() {
        let mut manifest = Manifest {
            id: "demo".into(),
            name: "Demo".into(),
            version: "1.0.0".into(),
            host_api: HOST_API,
            entry: "handle".into(),
            description: String::new(),
            events: vec!["relay.request.before_route".into()],
            permissions: vec![],
            http_origins: vec![],
            priority: 0,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            memory_mib: DEFAULT_MEMORY_MIB,
            config_schema: json!({}),
            ui: None,
        };
        assert!(manifest.validate().is_err());
        manifest.permissions.push("relay:write".into());
        assert!(manifest.validate().is_ok());
        manifest.id = "Bad".into();
        assert!(manifest.validate().is_err());
    }
    #[test]
    fn package_requires_wasm_magic_and_manifest() {
        assert!(parse_package(b"not a zip").is_err());
    }
    #[test]
    fn package_reader_stops_at_the_first_excess_byte() {
        use std::io::Read;
        let mut source = std::io::repeat(b'x').take(1024 * 1024 * 1024);
        let mut total = 0;
        assert!(read_package_entry(&mut source, 32, "too big", &mut total).is_err());
        assert_eq!(source.limit(), 1024 * 1024 * 1024 - 33);
        assert_eq!(total, 0);
    }
    #[test]
    fn package_rejects_oversized_decompressed_entries_and_total() {
        use std::io::Write;
        fn archive(entries: &[(&str, usize)]) -> Vec<u8> {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options: zip::write::FileOptions<'_, ()> = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (index, (name, size)) in entries.iter().enumerate() {
                let name = name.replace("duplicate", &index.to_string());
                zip.start_file(&name, options).unwrap();
                if name.starts_with("manifest.json") {
                    let prefix = br#"{"id":"demo"}"#;
                    zip.write_all(prefix).unwrap();
                    zip.write_all(&vec![b' '; *size - prefix.len()]).unwrap();
                } else {
                    zip.write_all(&vec![b' '; *size]).unwrap();
                }
            }
            zip.finish().unwrap().into_inner()
        }
        for (entries, expected) in [
            (
                vec![("manifest.json", 1024 * 1024 + 1)],
                "manifest.json exceeds",
            ),
            (
                vec![("plugin.wasm", MAX_WASM_BYTES + 1)],
                "plugin.wasm exceeds",
            ),
            (
                vec![("ui/big", MAX_UI_FILE_BYTES + 1)],
                "ui file big exceeds",
            ),
            (
                (0..11)
                    .map(|_| ("ui/duplicate", MAX_UI_FILE_BYTES))
                    .collect(),
                "package decompressed content exceeds",
            ),
        ] {
            let bytes = archive(&entries);
            let error = parse_package(&bytes)
                .err()
                .expect("oversized entry accepted");
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn host_responses_stop_before_an_unbounded_chunked_body_finishes() {
        use axum::{Router, body::Body, routing::any};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().fallback(any(|| async {
                    let first = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>(vec![b'x'; MAX_IO_BYTES + 1])
                    });
                    Body::from_stream(futures_util::StreamExt::chain(
                        first,
                        futures_util::stream::pending(),
                    ))
                })),
            )
            .await
            .unwrap();
        });
        let manifest: Manifest = serde_json::from_value(json!({
            "id":"test", "name":"Test", "version":"1.0.0",
            "permissions":["http","admin"], "http_origins":[base],
        }))
        .unwrap();
        let http = reqwest::Client::new();
        for admin in [false, true] {
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                if admin {
                    host_admin(
                        Some(AdminContext {
                            base_url: base.clone(),
                            cookie: "session=test".into(),
                        }),
                        &manifest,
                        json!({"path":"/large","method":"GET"}),
                    )
                    .await
                } else {
                    host_http(
                        &http,
                        &manifest,
                        json!({"url":format!("{base}/large")}),
                        None,
                        None,
                    )
                    .await
                }
            })
            .await
            .expect("response reader waited for an unbounded body");
            assert_eq!(
                result.unwrap_err(),
                if admin {
                    "admin response exceeds 1 MiB"
                } else {
                    "http response exceeds 1 MiB"
                }
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn admin_transport_never_uses_the_host_http_proxy() {
        use axum::{Router, routing::any};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().fallback(any(|| async { "direct" })))
                .await
                .unwrap();
        });
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_address = proxy.local_addr().unwrap();
        let proxied = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{proxy_address}")).unwrap())
            .build()
            .unwrap();
        let external = tokio::spawn(async move {
            let _ = proxied.get("http://external.test/ping").send().await;
        });
        let (connection, _) = proxy.accept().await.unwrap();
        drop(connection);
        external.await.unwrap();
        let manifest: Manifest = serde_json::from_value(json!({
            "id":"test", "name":"Test", "version":"1.0.0", "permissions":["admin"],
        }))
        .unwrap();
        let call = host_admin(
            Some(AdminContext {
                base_url: base,
                cookie: "private-session".into(),
            }),
            &manifest,
            json!({"method":"GET", "path":"/status"}),
        );
        tokio::select! {
            result = call => assert_eq!(result.unwrap()["body"], "direct"),
            _ = proxy.accept() => panic!("admin session was sent through the outbound proxy"),
        }
        server.abort();
    }
    #[test]
    fn provider_fetch_payload_applies_builtin_rewrite_host_side() {
        let provider = crate::Provider {
            id: 7,
            name: "plug".into(),
            protocol: crate::ProviderProtocol::OpenAI,
            endpoint: "plugin://echo".into(),
            models: vec!["plugin-chat".into()],
            key_count: 1,
            group_id: String::new(),
            enabled: true,
            plugin_id: Some("echo".into()),
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        let rewrite = crate::rewrite::RewriteConfig {
            headers: vec![
                crate::rewrite::HeaderRule {
                    name: "X-Trace".into(),
                    value: "trace".into(),
                },
                // Managed headers never reach the plugin.
                crate::rewrite::HeaderRule {
                    name: "Authorization".into(),
                    value: "Bearer evil".into(),
                },
            ],
            param_replace: vec![crate::rewrite::ParamReplaceRule {
                field: "logprobs".into(),
                pattern: "SECRET".into(),
                replacement: "PUBLIC".into(),
            }],
            param_defaults: vec![crate::rewrite::ParamDefaultRule {
                field: "temperature".into(),
                value: json!(0.3),
            }],
            ..Default::default()
        };
        let mut request = crate::protocol::ChatRequest {
            model: "plugin-chat".into(),
            messages: vec![crate::protocol::Message::new(
                crate::protocol::Role::User,
                "hi",
            )],
            ..Default::default()
        };
        request
            .passthrough
            .insert("logprobs".into(), json!("SECRET"));
        let headers = crate::rewrite::header_pairs(&rewrite);
        let payload = provider_fetch_payload(
            ProviderFetchTarget {
                provider: &provider,
                secret: "sk-secret",
                model: "real-model",
                protocol: crate::protocol::Protocol::OpenAI,
            },
            &request,
            &rewrite,
            &headers,
            None,
        )
        .unwrap();
        assert_eq!(payload["model"], "real-model");
        assert_eq!(payload["secret"], "sk-secret");
        assert_eq!(
            payload["headers"],
            json!([{"name": "X-Trace", "value": "trace"}])
        );
        // The shared request already carries rewritten values host-side, so
        // plugins that know nothing about rewriting forward them unchanged.
        assert_eq!(payload["request"]["model"], "real-model");
        assert_eq!(payload["request"]["temperature"], 0.3);
        assert_eq!(payload["request"]["passthrough"]["logprobs"], "PUBLIC");
        assert!(payload.get("param_defaults").is_none());
    }

    #[test]
    fn provider_fetch_payload_applies_non_idempotent_model_rule_once() {
        let provider = crate::Provider {
            id: 7,
            name: "plug".into(),
            protocol: crate::ProviderProtocol::OpenAI,
            endpoint: "plugin://echo".into(),
            models: vec!["a-model".into()],
            key_count: 1,
            group_id: String::new(),
            enabled: true,
            plugin_id: Some("echo".into()),
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        let rewrite = crate::rewrite::RewriteConfig {
            param_replace: vec![crate::rewrite::ParamReplaceRule {
                field: "model".into(),
                pattern: "a".into(),
                replacement: "aa".into(),
            }],
            ..Default::default()
        };
        let request = crate::protocol::ChatRequest {
            model: "a-model".into(),
            messages: vec![crate::protocol::Message::new(
                crate::protocol::Role::User,
                "hi",
            )],
            ..Default::default()
        };
        // The caller computes the effective model from the ORIGINAL model
        // exactly once, mirroring server.rs / probe.rs.
        let effective = crate::rewrite::effective_model_for("a-model", &rewrite);
        assert_eq!(effective, "aa-model");
        let payload = provider_fetch_payload(
            ProviderFetchTarget {
                provider: &provider,
                secret: "sk-secret",
                model: &effective,
                protocol: crate::protocol::Protocol::OpenAI,
            },
            &request,
            &rewrite,
            &[],
            None,
        )
        .unwrap();
        assert_eq!(payload["model"], "aa-model");
        assert_eq!(
            payload["request"]["model"], "aa-model",
            "non-idempotent model rule must not run twice"
        );
    }

    #[test]
    fn provider_fetch_payload_maps_final_hook_body_for_every_protocol_without_rewriting_twice() {
        use crate::protocol::{ChatRequest, Message, Protocol, Role};
        let provider = crate::Provider {
            id: 7,
            name: "plug".into(),
            protocol: crate::ProviderProtocol::OpenAI,
            endpoint: "plugin://echo".into(),
            models: vec!["a-model".into()],
            key_count: 1,
            group_id: String::new(),
            enabled: true,
            plugin_id: Some("echo".into()),
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        let request = ChatRequest {
            model: "a-model".into(),
            messages: vec![Message::new(Role::User, "original")],
            max_tokens: Some(17),
            stream: true,
            ..Default::default()
        };
        let rewrite = crate::rewrite::RewriteConfig {
            param_replace: vec![
                crate::rewrite::ParamReplaceRule {
                    field: "model".into(),
                    pattern: "a".into(),
                    replacement: "aa".into(),
                },
                crate::rewrite::ParamReplaceRule {
                    field: "custom_string".into(),
                    pattern: "hook".into(),
                    replacement: "duplicated".into(),
                },
            ],
            param_defaults: vec![crate::rewrite::ParamDefaultRule {
                field: "resurrect".into(),
                value: json!(true),
            }],
            ..Default::default()
        };
        for (protocol, body) in [
            (
                Protocol::OpenAI,
                json!({"model":"aa-model","messages":[{"role":"user","content":"final"}],"max_tokens":37,"temperature":0.3,"stream":true,"custom_string":"hook-value"}),
            ),
            (
                Protocol::Anthropic,
                json!({"model":"aa-model","messages":[{"role":"user","content":"final"}],"max_tokens":37,"temperature":0.3,"stream":true,"custom_string":"hook-value"}),
            ),
            (
                Protocol::OpenAIResponses,
                json!({"model":"aa-model","input":"final","max_output_tokens":37,"temperature":0.3,"stream":true,"custom_string":"hook-value"}),
            ),
            (
                Protocol::Gemini,
                json!({"contents":[{"role":"user","parts":[{"text":"final"}]}],"generationConfig":{"maxOutputTokens":37,"temperature":0.3},"custom_string":"hook-value"}),
            ),
        ] {
            let payload = provider_fetch_payload(
                ProviderFetchTarget {
                    provider: &provider,
                    secret: "secret",
                    model: "aa-model",
                    protocol,
                },
                &request,
                &rewrite,
                &[],
                Some(body),
            )
            .unwrap();
            assert_eq!(payload["model"], "aa-model", "{protocol:?}");
            assert_eq!(payload["stream"], true, "{protocol:?}");
            assert_eq!(payload["request"]["max_tokens"], 37, "{protocol:?}");
            assert_eq!(payload["request"]["temperature"], 0.3, "{protocol:?}");
            assert_eq!(
                payload["request"]["messages"][0]["text"], "final",
                "{protocol:?}"
            );
            assert_eq!(
                payload["request"]["passthrough"]["custom_string"], "hook-value",
                "{protocol:?}"
            );
            assert!(
                payload["request"]["passthrough"].get("resurrect").is_none(),
                "{protocol:?}"
            );
            assert!(
                provider_fetch_payload(
                    ProviderFetchTarget {
                        provider: &provider,
                        secret: "secret",
                        model: "aa-model",
                        protocol,
                    },
                    &request,
                    &rewrite,
                    &[],
                    Some(json!({}))
                )
                .is_err()
            );
        }
    }

    fn ui_record(entry: &str, files: &[(&str, &str)]) -> PluginRecord {
        let mut bundle = serde_json::Map::new();
        for (path, content) in files {
            use base64::Engine;
            bundle.insert(
                (*path).to_string(),
                json!(base64::engine::general_purpose::STANDARD.encode(content.as_bytes())),
            );
        }
        PluginRecord {
            id: "ui-demo".into(),
            name: "UI Demo".into(),
            version: "1.0.0".into(),
            enabled: true,
            status: "enabled".into(),
            manifest: Manifest {
                id: "ui-demo".into(),
                name: "UI Demo".into(),
                version: "1.0.0".into(),
                host_api: HOST_API,
                entry: "handle".into(),
                description: String::new(),
                events: Vec::new(),
                permissions: Vec::new(),
                http_origins: Vec::new(),
                priority: 0,
                timeout_ms: DEFAULT_TIMEOUT_MS,
                memory_mib: DEFAULT_MEMORY_MIB,
                config_schema: json!({}),
                ui: Some(UiManifest {
                    entry: entry.into(),
                    title: "UI Demo".into(),
                }),
            },
            config: json!({}),
            wasm: Vec::new(),
            ui_bundle: Value::Object(bundle),
            sha256: String::new(),
            installed_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn ui_document_rewrites_script_tags_modules_and_relative_assets() {
        let record = ui_record(
            "index.html",
            &[
                (
                    "index.html",
                    r#"<!doctype html><html><head>
<script src="./js/classic.js" defer id="classic"></script>
<script async src='js/bundle.js' type="text/javascript" data-kind="async"></script>
<script id="main" type="module" src="js/main.js"></script>
</head><body><img src="./img/pin.png"><div style="background:url('img/pin.png')"></div></body></html>"#,
                ),
                ("js/classic.js", "window.__classic = true;"),
                ("js/bundle.js", "window.__bundle = true;"),
                (
                    "js/main.js",
                    "import { answer } from './dep.js';\nimport './side.js';\nconst lazy = () => import('./lazy.js');\nconst text = \"from './dep.js'\";\nwindow.__answer = answer;\n",
                ),
                ("js/dep.js", "export const answer = 42;\n"),
                ("js/side.js", "window.__side = true;\n"),
                ("js/lazy.js", "export const lazy = 1;\n"),
                ("img/pin.png", "png"),
            ],
        );
        let document = ui_document(&record, "sepia_plugin_test").unwrap();
        assert!(document.contains("default-src 'none'"));
        assert!(document.contains("connect-src 'none'"));
        assert!(document.contains("script-src 'unsafe-inline' data:"));
        assert!(!document.contains("https:"));
        assert!(document.contains("<script defer id=\"classic\">"));
        assert!(!document.contains("src=\"./js/classic.js\""));
        assert!(document.contains("window.__classic = true;"));
        assert!(document.contains("<script async type=\"text/javascript\" data-kind=\"async\">"));
        assert!(document.contains("window.__bundle = true;"));
        assert!(document.contains(
            "<script id=\"main\" type=\"module\">import \"@sepia-plugin-ui/js/main.js\";</script>"
        ));
        assert!(!document.contains("src=\"js/main.js\""));
        assert!(document.contains("data:image/png;base64,"));
        assert!(!document.contains("src=\"./img/pin.png\""));
        assert!(!document.contains("url('img/pin.png')"));

        let map_start = document
            .find("<script type=\"importmap\">")
            .expect("import map")
            + "<script type=\"importmap\">".len();
        let map_end = map_start + document[map_start..].find("</script>").unwrap();
        let import_map: Value = serde_json::from_str(&document[map_start..map_end]).unwrap();
        assert!(
            document.find("<script type=\"importmap\">").unwrap()
                < document.find("type=\"module\"").unwrap()
        );
        use base64::Engine;
        let main_data = import_map["imports"]["@sepia-plugin-ui/js/main.js"]
            .as_str()
            .expect("main module mapped");
        let encoded = main_data
            .strip_prefix("data:text/javascript;base64,")
            .expect("module data URL");
        let main_source = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
        )
        .unwrap();
        assert!(main_source.contains("from \"@sepia-plugin-ui/js/dep.js\""));
        assert!(main_source.contains("import \"@sepia-plugin-ui/js/side.js\";"));
        assert!(main_source.contains("import(\"@sepia-plugin-ui/js/lazy.js\")"));
        assert!(main_source.contains("\"from './dep.js'\""));
        assert!(import_map["imports"]["@sepia-plugin-ui/js/dep.js"].is_string());
    }

    #[test]
    fn ui_document_preserves_css_import_conditions() {
        let record = ui_record(
            "index.html",
            &[
                (
                    "index.html",
                    r#"<html><head><style>@import "print.css" print;
@import 'print.css' layer(print) supports(display: grid) screen and (min-width: 600px);</style></head><body></body></html>"#,
                ),
                ("print.css", "body { display: none; }"),
            ],
        );
        let document = ui_document(&record, "test-session").unwrap();
        assert!(document.contains("@import \"data:text/css;base64,"));
        assert!(document.contains("\" print;"), "{document}");
        assert!(
            document
                .contains("' layer(print) supports(display: grid) screen and (min-width: 600px);"),
            "{document}"
        );
    }

    #[test]
    fn ui_document_escapes_inline_script_content_and_session() {
        let record = ui_record(
            "index.html",
            &[
                (
                    "index.html",
                    "<html><head><script src=\"evil.js\"></script></head><body></body></html>",
                ),
                (
                    "evil.js",
                    "const close = \"</script><script>window.pwned=1</script>\";\nconst comment = \"<!-- <script>\";\nwindow.ok = true;",
                ),
            ],
        );
        let document = ui_document(&record, "sepia_plugin_test").unwrap();
        assert!(!document.contains("</script><script>window.pwned"));
        assert!(!document.contains("<!-- <script>"));
        assert!(document.contains("<\\/script>"));
        assert!(document.contains("\\x3C!--"));
        assert!(document.contains("window.ok = true;"));
        assert_eq!(document.matches("</script>").count(), 2);

        let attacked = ui_document(&record, "x\"</script><script>alert(1)</script>").unwrap();
        assert!(!attacked.contains("</script><script>alert(1)"));
        assert!(attacked.contains("\\u003c/script\\u003e"));
        assert_eq!(attacked.matches("</script>").count(), 2);
    }

    #[test]
    fn ui_document_supports_nested_entry_and_inline_module_imports() {
        let record = ui_record(
            "pages/index.html",
            &[
                (
                    "pages/index.html",
                    "<html><head><script src=\"./app.js\"></script><script type=\"module\">import { value } from \"../lib/value.js\"; window.__value = value;</script></head></html>",
                ),
                ("pages/app.js", "window.__nested = true;"),
                ("lib/value.js", "export const value = 7;"),
            ],
        );
        let document = ui_document(&record, "sepia_plugin_test").unwrap();
        assert!(document.contains("window.__nested = true;"));
        assert!(document.contains("from \"@sepia-plugin-ui/lib/value.js\""));
        assert!(document.contains("@sepia-plugin-ui/lib/value.js"));
        let import_map = document.find("<script type=\"importmap\">").unwrap();
        let inline_module = document.find("import { value }").unwrap();
        assert!(import_map < inline_module);
    }

    #[test]
    fn module_rewriter_ignores_comments_strings_and_regexes() {
        let js_paths: std::collections::BTreeSet<String> =
            ["js/a.js", "js/b.js", "js/c.js", "js/d.js"]
                .into_iter()
                .map(str::to_string)
                .collect();
        let source = "// import './a.js'\n/* export * from './b.js' */\nimport './a.js';\nimport x, { y as z } from './b.js';\nexport * as c from './c.js';\nconst lazy = () => import('./d.js');\nconst text = \"import './a.js'\";\nconst regex = /from '\\.\\/a\\.js'/;\n";
        let (rewritten, changed) = rewrite_module_specifiers(source, "js/main.js", &js_paths);
        assert!(changed);
        assert!(rewritten.contains("// import './a.js'"));
        assert!(rewritten.contains("/* export * from './b.js' */"));
        assert!(rewritten.contains("import \"@sepia-plugin-ui/js/a.js\";"));
        assert!(rewritten.contains("from \"@sepia-plugin-ui/js/b.js\""));
        assert!(rewritten.contains("export * as c from \"@sepia-plugin-ui/js/c.js\";"));
        assert!(rewritten.contains("import(\"@sepia-plugin-ui/js/d.js\")"));
        assert!(rewritten.contains("const text = \"import './a.js'\";"));
        assert!(rewritten.contains("const regex = /from '\\.\\/a\\.js'/;"));
    }
}
