//! Local privacy protection for chat inference. Sensitive spans in the
//! request text are detected with local rules BEFORE anything is sent
//! upstream; the policy warns, blocks, or replaces each span with a
//! request-scoped placeholder that the reply restores.
//!
//! Detection covers the shared `ChatRequest` text only: system text, message
//! text, tool-call arguments and tool results. Opaque continuation data
//! (`Message::responses_reasoning`, thinking blocks, plaintext reasoning) is
//! protocol state the upstream signs or decrypts, so it is never inspected.
//!
//! A placeholder is derived from the gateway master key, so one value keeps
//! one placeholder across turns and restarts. The plaintext↔placeholder map
//! lives in the request's memory only: it is never logged or persisted.
//!
//! The built-in rules, validators, boundary checks, allowlist matching and
//! placeholder derivation are a Rust port of the privacy module of AstrLink
//! (https://github.com/Calcium-Ion/AstrLink, Apache-2.0), modified for this
//! gateway; see `frontend/THIRD_PARTY_NOTICES.md`.
use crate::protocol::{ChatRequest, ChatResponse, ContentBlock, StreamEvent};
use hmac::{Hmac, Mac};
use ipnet::IpNet;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

const DERIVATION_INFO: &[u8] = b"sepia/privacy-placeholder/v1";
const PLACEHOLDER_HEX: usize = 16;
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^<[a-z_]+_[0-9a-f]{16}>$").expect("placeholder pattern"));
static LOWER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_]*$").expect("name pattern"));
static CONSTANT_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z_][A-Z0-9_]*$").expect("name pattern"));
static CAMEL_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9]*(?:[A-Z][a-z0-9]+)+$").expect("name pattern"));
static PASCAL_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[A-Z][a-z0-9]+)+$").expect("name pattern"));

/// What the policy does with a request that carries sensitive content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Warn,
    Block,
    Redact,
}

/// Every detection category. Chinese mobile numbers and resident identity
/// numbers extend the category set the rules were ported from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Email,
    Phone,
    CnMobile,
    IdCard,
    Account,
    PaymentCard,
    IpAddress,
    Url,
    CommonSecret,
}

impl Kind {
    pub const ALL: [Kind; 9] = [
        Kind::Email,
        Kind::Phone,
        Kind::CnMobile,
        Kind::IdCard,
        Kind::Account,
        Kind::PaymentCard,
        Kind::IpAddress,
        Kind::Url,
        Kind::CommonSecret,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Email => "email",
            Kind::Phone => "phone",
            Kind::CnMobile => "cn_mobile",
            Kind::IdCard => "id_card",
            Kind::Account => "account",
            Kind::PaymentCard => "payment_card",
            Kind::IpAddress => "ip_address",
            Kind::Url => "url",
            Kind::CommonSecret => "common_secret",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == id)
    }

    /// More specific categories win a span that several rules match.
    fn priority(self) -> u8 {
        match self {
            Kind::CommonSecret => 8,
            Kind::PaymentCard => 7,
            Kind::CnMobile | Kind::IdCard => 6,
            Kind::Phone => 5,
            Kind::Email => 4,
            Kind::Account => 3,
            Kind::IpAddress => 2,
            Kind::Url => 1,
        }
    }
}

/// The workspace settings that configure privacy protection.
pub const SETTING_KEYS: [&str; 6] = [
    "privacy_enabled",
    "privacy_action",
    "privacy_restore",
    "privacy_kinds",
    "privacy_allowlist",
    "privacy_custom_rules",
];

/// Value contract for the `privacy_*` workspace settings.
pub fn validate_setting(key: &str, value: &Value) -> Result<(), String> {
    match key {
        "privacy_enabled" | "privacy_restore" => {
            if !value.is_boolean() {
                return Err(format!("{key} must be true or false"));
            }
        }
        "privacy_action" => match value.as_str() {
            Some("warn" | "block" | "redact") => {}
            _ => return Err("privacy_action must be warn, block or redact".into()),
        },
        "privacy_kinds" => {
            let kinds = value
                .as_array()
                .ok_or("privacy_kinds must be an array of category ids")?;
            if kinds
                .iter()
                .any(|kind| kind.as_str().is_none_or(|id| Kind::parse(id).is_none()))
            {
                return Err("privacy_kinds contains an unknown category".into());
            }
        }
        "privacy_allowlist" => {
            let entries = value
                .as_array()
                .ok_or("privacy_allowlist must be an array of strings")?;
            if entries.len() > 500 {
                return Err("privacy_allowlist accepts at most 500 entries".into());
            }
            for entry in entries {
                let Some(entry) = entry.as_str() else {
                    return Err("privacy_allowlist must be an array of strings".into());
                };
                if entry.trim().is_empty() || entry.len() > 256 {
                    return Err("privacy_allowlist entries must be 1-256 characters".into());
                }
                if entry.contains('/') && entry.parse::<IpNet>().is_err() {
                    return Err(format!("invalid CIDR in privacy_allowlist: {entry}"));
                }
            }
        }
        "privacy_custom_rules" => {
            let rules = value
                .as_array()
                .ok_or("privacy_custom_rules must be an array of {kind, pattern}")?;
            if rules.len() > 100 {
                return Err("privacy_custom_rules accepts at most 100 rules".into());
            }
            for (index, rule) in rules.iter().enumerate() {
                if !rule
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(Kind::parse)
                    .is_some()
                {
                    return Err(format!("privacy_custom_rules[{index}]: unknown kind"));
                }
                let pattern = rule
                    .get("pattern")
                    .and_then(Value::as_str)
                    .filter(|pattern| !pattern.is_empty() && pattern.len() <= 2000)
                    .ok_or_else(|| {
                        format!("privacy_custom_rules[{index}]: pattern must be 1-2000 characters")
                    })?;
                Regex::new(pattern).map_err(|error| {
                    format!("privacy_custom_rules[{index}]: invalid pattern: {error}")
                })?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Values the policy leaves untouched: exact literals, host suffixes for
/// addresses and URLs, and CIDR blocks.
#[derive(Debug, Default)]
struct Allowlist {
    literals: Vec<String>,
    suffixes: Vec<String>,
    blocks: Vec<IpNet>,
}

impl Allowlist {
    fn from_settings(value: Option<&Value>) -> Self {
        let Some(entries) = value.and_then(Value::as_array) else {
            return Self::default();
        };
        let mut result = Self::default();
        for entry in entries.iter().filter_map(Value::as_str) {
            let entry = entry.trim().to_lowercase();
            if entry.contains('/') {
                if let Ok(block) = entry.parse::<IpNet>() {
                    result.blocks.push(block.trunc());
                }
            } else if let Some(suffix) = entry.strip_prefix('.') {
                result.suffixes.push(suffix.to_owned());
            } else {
                // A bare host also exempts every address and URL beneath it.
                result.literals.push(entry.clone());
                result.suffixes.push(entry);
            }
        }
        result
    }

    fn allows(&self, kind: Kind, value: &str) -> bool {
        let normalized = value.trim().to_lowercase();
        if self.literals.contains(&normalized) {
            return true;
        }
        let host = match kind {
            Kind::Email => normalized.rsplit_once('@').map(|(_, host)| host.to_owned()),
            Kind::Url => url_host(&normalized).map(str::to_owned),
            _ => None,
        };
        if let Some(host) = host
            && self
                .suffixes
                .iter()
                .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
        {
            return true;
        }
        let address = match kind {
            Kind::IpAddress => normalized.parse().ok(),
            Kind::Url => url_host(&normalized).and_then(|host| host.parse().ok()),
            _ => None,
        };
        address.is_some_and(|address: std::net::IpAddr| {
            self.blocks.iter().any(|block| block.contains(&address))
        })
    }
}

/// Hostname of a URL without userinfo, port, brackets or trailing dot.
fn url_host(value: &str) -> Option<&str> {
    let rest = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split_once(']')?.0
    } else {
        authority
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
            .map_or(authority, |(host, _)| host)
    };
    Some(host.strip_suffix('.').unwrap_or(host))
}

enum Validator {
    PaymentCard,
    Phone,
    Account,
    Iban,
    IdCard,
    GenericSecret,
    /// A value assigned to a login password: short or low-entropy values are
    /// accepted, because a missed password leaves the gateway.
    Credential,
}

enum Boundary {
    PaymentCard,
    Email,
    Ipv6,
    GenericSecret,
    Credential,
}

/// A span adjustment applied after the rule matched.
enum Adjust {
    /// Drops sentence punctuation a Chinese sentence leaves glued to a
    /// value (Chinese text has no spaces to end it): fullwidth marks
    /// always, ASCII marks only when Han text follows, because a value may
    /// legitimately end in `!` or `?`.
    CredentialPunctuation,
    /// The same for a URL, where an ASCII sentence mark ending the span is
    /// never part of the address.
    UrlPunctuation,
}

/// A compiled detection rule. `value_group` narrows a match to the capture
/// group named `value`, so a rule such as `token=(?P<value>…)` replaces the
/// credential and leaves the key name readable.
struct Spec {
    kind: Kind,
    regex: Regex,
    value_group: Option<usize>,
    validator: Option<Validator>,
    boundary: Option<Boundary>,
    adjust: Option<Adjust>,
}

impl Spec {
    fn new(
        kind: Kind,
        pattern: &str,
        validator: Option<Validator>,
        boundary: Option<Boundary>,
    ) -> Option<Self> {
        let regex = Regex::new(pattern).ok()?;
        let value_group = regex.capture_names().position(|name| name == Some("value"));
        Some(Self {
            kind,
            regex,
            value_group,
            validator,
            boundary,
            adjust: None,
        })
    }

    /// A login-password rule: any value shape of six or more characters,
    /// with sentence punctuation trimmed.
    fn credential(pattern: &str) -> Option<Self> {
        Self::new(
            Kind::CommonSecret,
            pattern,
            Some(Validator::Credential),
            Some(Boundary::Credential),
        )
        .map(|mut spec| {
            spec.adjust = Some(Adjust::CredentialPunctuation);
            spec
        })
    }

    fn spans<'t>(&self, text: &'t str) -> Vec<(usize, usize, &'t str)> {
        let mut spans = Vec::new();
        for captures in self.regex.captures_iter(text) {
            let group = match self.value_group {
                Some(index) => captures.get(index),
                None => captures.get(0),
            };
            let Some(group) = group else {
                continue;
            };
            let (start, mut end) = (group.start(), group.end());
            if let Some(adjust) = &self.adjust {
                end = trim_terminal_punctuation(
                    text,
                    start,
                    end,
                    matches!(adjust, Adjust::UrlPunctuation),
                );
            }
            let Some(value) = text.get(start..end).filter(|value| !value.is_empty()) else {
                continue;
            };
            let boundary_ok = match self.boundary {
                Some(Boundary::PaymentCard) => payment_card_boundary(text, start, end),
                Some(Boundary::Email) => email_boundary(text, end),
                Some(Boundary::Ipv6) => ipv6_boundary(text, start, end),
                Some(Boundary::GenericSecret) => generic_secret_boundary(text, end),
                Some(Boundary::Credential) => credential_boundary(text, end),
                None => true,
            };
            let valid = match self.validator {
                Some(Validator::PaymentCard) => valid_payment_card(value),
                Some(Validator::Phone) => valid_phone(value),
                Some(Validator::Account) => valid_account(value),
                Some(Validator::Iban) => valid_iban(value),
                Some(Validator::IdCard) => valid_id_card(value),
                Some(Validator::GenericSecret) => plausible_generic_secret(value),
                Some(Validator::Credential) => plausible_credential(value),
                None => true,
            };
            if boundary_ok && valid {
                spans.push((start, end, value));
            }
        }
        spans
    }
}

fn builtin_specs() -> Vec<Spec> {
    [
        // Known credential formats.
        Spec::new(
            Kind::CommonSecret,
            r"\b(?:sk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
            None,
            None,
        ),
        // An HTTP bearer credential (RFC 6750 b64token, which covers JWTs).
        // Only the token is replaced; "Bearer" stays.
        Spec::new(
            Kind::CommonSecret,
            r"(?i)\bbearer[ \t]+(?P<value>[A-Za-z0-9._~+/-]{16,}=*)",
            Some(Validator::GenericSecret),
            Some(Boundary::GenericSecret),
        ),
        // A credential assigned to a key in prose, code, env files, YAML,
        // JSON and query strings. Only the value is replaced.
        Spec::new(
            Kind::CommonSecret,
            r#"(?i)(?:^|[^A-Za-z0-9])(?:api[_-]?key|(?:(?:access|auth|refresh)[_-]?)?token|secret)["']?\s*[:=]\s*["']?(?P<value>[A-Za-z0-9_./+=-]{12,})"#,
            Some(Validator::GenericSecret),
            Some(Boundary::GenericSecret),
        ),
        // A login value written in prose, forms, env files or JSON. The value
        // may be short and may contain any punctuation (and, when quoted,
        // spaces), so these rules are broader than the API-key rule above: a
        // missed value leaves the gateway, while a false hit only becomes a
        // placeholder the reply restores. Quoted values end at their quote,
        // and a quoted key (`"password": "…"` in JSON or env files) is
        // followed through its closing quote.
        Spec::credential(
            r#"(?i)(?:^|[^A-Za-z0-9])(?:password|passwd|pwd|passphrase)(?:是|为|\s)*["']?[:=：]\s*"(?P<value>[^"]{6,})""#,
        ),
        Spec::credential(
            r#"(?i)(?:^|[^A-Za-z0-9])(?:password|passwd|pwd|passphrase)(?:是|为|\s)*["']?[:=：]\s*'(?P<value>[^']{6,})'"#,
        ),
        Spec::credential(
            r##"(?i)(?:^|[^A-Za-z0-9])(?:password|passwd|pwd|passphrase)(?:是|为|\s)*["']?[:=：]\s*(?P<value>[^\s\p{Han}“”‘’"']{6,})"##,
        ),
        // The same in Chinese prose. Chinese has no spaces, so the value
        // runs until whitespace, a Han character or a quote.
        Spec::credential(
            r#"(?:密码|口令|密钥|通行码|验证码)(?:是|为|[:=：]|\s)*["']?(?P<value>[^\s\p{Han}“”‘’"']{6,})"#,
        ),
        Spec::new(
            Kind::PaymentCard,
            r"\b[0-9](?:[ -]?[0-9]){12,18}\b",
            Some(Validator::PaymentCard),
            Some(Boundary::PaymentCard),
        ),
        // A numeric final domain label is typically a package version
        // (package@1.2.3), so the suffix must be alphabetic or punycode.
        Spec::new(
            Kind::Email,
            r"(?i)\b[A-Z0-9.!#$%&'*+/=?^_`{|}~-]+@(?:[A-Z0-9](?:[A-Z0-9-]{0,61}[A-Z0-9])?\.)+(?:XN--[A-Z0-9](?:[A-Z0-9-]{0,57}[A-Z0-9])?|[A-Z]{2,63})\b",
            None,
            Some(Boundary::Email),
        ),
        Spec::new(
            Kind::Account,
            r"\b[A-Z]{2}[0-9]{2}[A-Z0-9]{11,30}\b",
            Some(Validator::Iban),
            None,
        ),
        Spec::new(
            Kind::Account,
            r"(?i)\b(?:account|acct)\s*(?:number|no\.?|#)?\s*[:=-]\s*[0-9][0-9 -]{6,22}[0-9]\b",
            Some(Validator::Account),
            None,
        ),
        Spec::new(
            Kind::Phone,
            r"\+[1-9][0-9 ()-]{8,20}[0-9]",
            Some(Validator::Phone),
            None,
        ),
        Spec::new(
            Kind::Phone,
            r"(?:\([0-9]{2,4}\)[- .]?|\b[0-9]{2,4}[-.])[0-9]{3,4}[-.][0-9]{3,4}\b",
            Some(Validator::Phone),
            None,
        ),
        // Mainland China mobile numbers.
        Spec::new(Kind::CnMobile, r"\b1[3-9][0-9]{9}\b", None, None),
        // Mainland China resident identity number (18 characters, GB 11643
        // checksum); the final character may be X.
        Spec::new(
            Kind::IdCard,
            r"\b[1-9][0-9]{5}(?:19|20)[0-9]{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12][0-9]|3[01])[0-9]{3}[0-9Xx]\b",
            Some(Validator::IdCard),
            None,
        ),
        Spec::new(Kind::Url, r#"https?://[^\s<>"'\p{Han}]+"#, None, None).map(|mut spec| {
            spec.adjust = Some(Adjust::UrlPunctuation);
            spec
        }),
        Spec::new(
            Kind::IpAddress,
            r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b",
            None,
            None,
        ),
        Spec::new(
            Kind::IpAddress,
            r"(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4}",
            None,
            Some(Boundary::Ipv6),
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn decimal_digits(value: &str) -> Vec<u8> {
    value.bytes().filter(|byte| byte.is_ascii_digit()).collect()
}

fn all_same(digits: &[u8]) -> bool {
    digits.windows(2).all(|pair| pair[0] == pair[1])
}

/// Luhn check over the digits, plus the common card grouping layouts. Luhn
/// alone accepts roughly one in ten arbitrary digit sequences, so SVG
/// coordinates must not become cards just because their digits concatenate
/// to a valid checksum.
fn valid_payment_card(value: &str) -> bool {
    let digits = decimal_digits(value);
    if !(13..=19).contains(&digits.len()) || all_same(&digits) {
        return false;
    }
    let separator = if value.contains('-') {
        if value.contains(' ') {
            return false;
        }
        '-'
    } else {
        ' '
    };
    let lengths: Vec<usize> = value.split(separator).map(str::len).collect();
    if lengths.len() > 1 {
        let grouped = (lengths.len() == 3
            && lengths[0] == 4
            && lengths[1] == 6
            && matches!(lengths[2], 4 | 5))
            || ((4..=5).contains(&lengths.len())
                && lengths[..lengths.len() - 1]
                    .iter()
                    .all(|length| *length == 4)
                && (1..=4).contains(lengths.last().unwrap_or(&0)));
        if !grouped {
            return false;
        }
    }
    let parity = digits.len() % 2;
    let sum: u32 = digits.iter().enumerate().fold(0, |sum, (index, digit)| {
        let mut number = u32::from(digit - b'0');
        if index % 2 == parity {
            number *= 2;
            if number > 9 {
                number -= 9;
            }
        }
        sum + number
    });
    sum.is_multiple_of(10)
}

fn payment_card_boundary(text: &str, start: usize, end: usize) -> bool {
    // Neither half of a decimal number is a card.
    let bytes = text.as_bytes();
    if start >= 2 && bytes[start - 1] == b'.' && bytes[start - 2].is_ascii_digit() {
        return false;
    }
    !(end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit())
}

fn email_boundary(text: &str, end: usize) -> bool {
    let bytes = text.as_bytes();
    // Avoid accepting only the alphabetic prefix of a longer domain label or
    // version suffix. A sentence-ending dot is still outside the email span.
    match bytes.get(end) {
        Some(b'-') => false,
        Some(b'.') => bytes
            .get(end + 1)
            .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != b'-'),
        _ => true,
    }
}

fn ipv6_boundary(text: &str, start: usize, end: usize) -> bool {
    let identifier = |byte: u8| byte == b':' || byte == b'_' || byte.is_ascii_alphanumeric();
    let bytes = text.as_bytes();
    !(start > 0 && identifier(bytes[start - 1]))
        && bytes.get(end).is_none_or(|byte| !identifier(*byte))
}

fn valid_phone(value: &str) -> bool {
    let digits = decimal_digits(value);
    (10..=15).contains(&digits.len()) && !all_same(&digits)
}

fn valid_account(value: &str) -> bool {
    let digits = decimal_digits(value);
    (8..=20).contains(&digits.len()) && !all_same(&digits)
}

fn valid_iban(value: &str) -> bool {
    let compact = value.replace(' ', "");
    if !(15..=34).contains(&compact.len()) {
        return false;
    }
    let mut remainder: u32 = 0;
    for character in compact[4..].chars().chain(compact[..4].chars()) {
        let number = match character {
            '0'..='9' => character as u32 - '0' as u32,
            'A'..='Z' => character as u32 - 'A' as u32 + 10,
            _ => return false,
        };
        remainder = if character.is_ascii_digit() {
            (remainder * 10 + number) % 97
        } else {
            (remainder * 100 + number) % 97
        };
    }
    remainder == 1
}

/// GB 11643-1999: ISO 7064 MOD 11-2 over the first 17 digits.
fn valid_id_card(value: &str) -> bool {
    const WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const CHECKS: [char; 11] = ['1', '0', 'X', '9', '8', '7', '6', '5', '4', '3', '2'];
    let bytes = value.as_bytes();
    if bytes.len() != 18 {
        return false;
    }
    let sum: u32 = bytes[..17]
        .iter()
        .zip(WEIGHTS)
        .map(|(digit, weight)| u32::from(digit - b'0') * weight)
        .sum();
    (bytes[17] as char).to_ascii_uppercase() == CHECKS[(sum % 11) as usize]
}

fn plausible_generic_secret(value: &str) -> bool {
    const STOPWORDS: [&str; 8] = [
        "example",
        "sample",
        "placeholder",
        "your_",
        "redacted",
        "xxxx",
        "secret_key",
        "changeme",
    ];
    // A generated credential is random, so it mixes characters and carries
    // at least 3 bits of Shannon entropy per byte.
    if !value.bytes().any(|byte| byte.is_ascii_digit()) || shannon_entropy(value) < 3.0 {
        return false;
    }
    if identifier_path(value) {
        return false;
    }
    let lower = value.to_lowercase();
    !STOPWORDS.iter().any(|word| lower.contains(word))
}

/// A value assigned to a login password: six or more characters that are
/// not a template or a description of the password.
fn plausible_credential(value: &str) -> bool {
    const NON_VALUES: [&str; 8] = [
        "password",
        "passwd",
        "passphrase",
        "example",
        "your_",
        "xxxx",
        "<",
        "changeme",
    ];
    // A template, markup or code reference (`${PASSWORD}`, `os.environ[`)
    // is not a value.
    if value.starts_with(['$', '{', '<', '%']) || value.ends_with(['[', '(', '{', '.', '<']) {
        return false;
    }
    let lower = value.to_lowercase();
    !NON_VALUES.iter().any(|needle| lower.contains(needle))
}

/// Rejects a value the text goes on to use as code or a template, such as
/// `os.environ[PASS]` or `${PASSWORD}`.
fn credential_boundary(text: &str, end: usize) -> bool {
    text.as_bytes()
        .get(end)
        .is_none_or(|byte| !matches!(byte, b'(' | b'[' | b'{' | b'$' | b'<' | b'%'))
}

/// Ends a value before sentence punctuation. Fullwidth marks are always
/// dropped. An ASCII sentence mark is dropped when Han text follows, or —
/// for a URL, where such a mark never belongs to the address — when
/// whitespace or the end of the text follows too.
fn trim_terminal_punctuation(text: &str, start: usize, mut end: usize, url: bool) -> usize {
    while let Some(last) = text[start..end].chars().next_back() {
        let next = text[end..].chars().next();
        let han_follows = next.is_some_and(|next| ('\u{4e00}'..='\u{9fff}').contains(&next));
        let fullwidth =
            ('\u{3000}'..='\u{303F}').contains(&last) || ('\u{FF00}'..='\u{FFEF}').contains(&last);
        let ascii_mark = matches!(last, ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}');
        let ascii_terminal =
            ascii_mark && (han_follows || (url && next.is_none_or(char::is_whitespace)));
        if !fullwidth && !ascii_terminal {
            break;
        }
        end -= last.len_utf8();
    }
    end
}

/// A dotted reference such as `process.env.API_KEY` or `settings.SECRET_KEY`.
fn identifier_path(value: &str) -> bool {
    let mut parts = value.split('.');
    let Some(head) = parts.next() else {
        return false;
    };
    if !LOWER_NAME.is_match(head) {
        return false;
    }
    parts.all(|part| {
        LOWER_NAME.is_match(part)
            || CONSTANT_NAME.is_match(part)
            || CAMEL_NAME.is_match(part)
            || PASCAL_NAME.is_match(part)
    })
}

fn generic_secret_boundary(text: &str, end: usize) -> bool {
    // Reject a value the text goes on to use as code or a template, such as
    // `config.get_token(` or `os.environ["TOKEN"]`.
    text.as_bytes()
        .get(end)
        .is_none_or(|byte| !matches!(byte, b'(' | b'[' | b'{' | b'$' | b'<' | b'%'))
}

fn shannon_entropy(value: &str) -> f64 {
    let mut counts = [0usize; 256];
    for byte in value.bytes() {
        counts[byte as usize] += 1;
    }
    let length = value.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let share = *count as f64 / length;
            -share * share.log2()
        })
        .sum()
}

/// The effective privacy policy of a runtime snapshot. `None` when
/// protection is switched off, which is the default.
pub struct Policy {
    pub action: Action,
    /// Whether replies get their placeholders restored.
    pub restore: bool,
    specs: Vec<Spec>,
    allowlist: Allowlist,
}

/// Builds the policy from workspace settings. Invalid persisted values fall
/// back to their defaults; saving a setting validates it first.
pub fn policy(settings: &HashMap<String, Value>) -> Option<Policy> {
    if !settings
        .get("privacy_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let action = match settings
        .get("privacy_action")
        .and_then(Value::as_str)
        .unwrap_or("redact")
    {
        "warn" => Action::Warn,
        "block" => Action::Block,
        _ => Action::Redact,
    };
    // An absent or empty list enables every category.
    let enabled: Vec<Kind> = settings
        .get("privacy_kinds")
        .and_then(Value::as_array)
        .map(|kinds| {
            kinds
                .iter()
                .filter_map(|kind| kind.as_str().and_then(Kind::parse))
                .collect()
        })
        .unwrap_or_default();
    let enabled = |kind: Kind| enabled.is_empty() || enabled.contains(&kind);
    let mut specs: Vec<Spec> = builtin_specs()
        .into_iter()
        .filter(|spec| enabled(spec.kind))
        .collect();
    for rule in settings
        .get("privacy_custom_rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (Some(kind), Some(pattern)) = (
            rule.get("kind")
                .and_then(Value::as_str)
                .and_then(Kind::parse),
            rule.get("pattern").and_then(Value::as_str),
        ) else {
            continue;
        };
        if enabled(kind)
            && let Some(spec) = Spec::new(kind, pattern, None, None)
        {
            specs.push(spec);
        }
    }
    Some(Policy {
        action,
        restore: settings
            .get("privacy_restore")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        specs,
        allowlist: Allowlist::from_settings(settings.get("privacy_allowlist")),
    })
}

/// HMAC key behind every placeholder suffix, derived from the gateway master
/// key. Deriving (rather than hashing the value bare) keeps an email or IP
/// from being recovered by enumeration.
pub fn placeholder_key(master: &[u8; 32]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(master).expect("HMAC accepts any key length");
    mac.update(DERIVATION_INFO);
    mac.finalize().into_bytes().into()
}

/// One placeholder standing in for one original value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redaction {
    pub placeholder: String,
    pub value: String,
}

/// What the policy did with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Nothing sensitive was found.
    Allow,
    Warn,
    Block,
    Redact,
}

pub struct Outcome {
    pub decision: Decision,
    /// Accepted findings per category. The request record stores these
    /// counts; the matched plaintext is never persisted.
    pub counts: BTreeMap<Kind, usize>,
    pub redactions: Vec<Redaction>,
}

impl Outcome {
    /// Error text for a blocked request: categories and counts, no values.
    pub fn block_message(&self) -> String {
        let categories = self
            .counts
            .iter()
            .map(|(kind, count)| format!("{} ({count})", kind.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        format!("request blocked by the privacy policy: {categories}")
    }

    pub fn decision_name(&self) -> &'static str {
        match self.decision {
            Decision::Allow => "allow",
            Decision::Warn => "warn",
            Decision::Block => "block",
            Decision::Redact => "redact",
        }
    }

    /// Short summary for the `X-Sepia-Privacy-Warning` response header.
    pub fn warning_summary(&self) -> String {
        self.counts
            .iter()
            .map(|(kind, count)| format!("{}x{count}", kind.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Mints one placeholder per distinct (category, value) pair.
struct Allocator<'a> {
    key: &'a [u8; 32],
    issued: HashMap<(Kind, String), String>,
}

impl Allocator<'_> {
    fn placeholder(&mut self, kind: Kind, value: &str) -> String {
        if let Some(placeholder) = self.issued.get(&(kind, value.to_owned())) {
            return placeholder.clone();
        }
        let mut mac =
            Hmac::<Sha256>::new_from_slice(self.key).expect("HMAC accepts any key length");
        mac.update(kind.as_str().as_bytes());
        mac.update(&[0]);
        mac.update(value.as_bytes());
        let digest = mac.finalize().into_bytes();
        let suffix: String = digest[..PLACEHOLDER_HEX / 2]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let placeholder = format!("<{}_{}>", kind.as_str(), suffix);
        self.issued
            .insert((kind, value.to_owned()), placeholder.clone());
        placeholder
    }
}

struct Finding<'t> {
    start: usize,
    end: usize,
    kind: Kind,
    value: &'t str,
}

/// Every accepted, non-overlapping span of one text segment, in text order.
fn detect<'t>(policy: &Policy, text: &'t str) -> Vec<Finding<'t>> {
    let mut candidates: Vec<Finding> = Vec::new();
    for spec in &policy.specs {
        for (start, end, value) in spec.spans(text) {
            // A value that is already a placeholder belongs to an earlier
            // turn; redacting it again would chain placeholders.
            if PLACEHOLDER.is_match(value) || policy.allowlist.allows(spec.kind, value) {
                continue;
            }
            candidates.push(Finding {
                start,
                end,
                kind: spec.kind,
                value,
            });
        }
    }
    // The most specific category wins a span several rules match, then the
    // longer span; overlaps are dropped so every byte is replaced once.
    candidates.sort_by(|left, right| {
        right
            .kind
            .priority()
            .cmp(&left.kind.priority())
            .then_with(|| (right.end - right.start).cmp(&(left.end - left.start)))
            .then_with(|| left.start.cmp(&right.start))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    let mut accepted: Vec<Finding> = Vec::new();
    for candidate in candidates {
        if accepted
            .iter()
            .all(|finding| candidate.end <= finding.start || candidate.start >= finding.end)
        {
            accepted.push(candidate);
        }
    }
    accepted.sort_by_key(|finding| finding.start);
    accepted
}

/// Finds the sensitive spans of one text segment. With `redact` the text is
/// rewritten in place; the other actions only count. Returns whether any
/// span was accepted.
fn inspect_text(
    policy: &Policy,
    redact: bool,
    allocator: &mut Allocator<'_>,
    counts: &mut BTreeMap<Kind, usize>,
    redactions: &mut Vec<Redaction>,
    text: &mut String,
) -> bool {
    let findings = detect(policy, text);
    if findings.is_empty() {
        return false;
    }
    for finding in &findings {
        *counts.entry(finding.kind).or_default() += 1;
    }
    if !redact {
        return true;
    }
    // The plan is resolved while the findings still borrow the text; the
    // text is then rebuilt from it.
    let mut replacements = Vec::with_capacity(findings.len());
    for finding in findings {
        let placeholder = allocator.placeholder(finding.kind, finding.value);
        if !redactions
            .iter()
            .any(|redaction| redaction.placeholder == placeholder)
        {
            redactions.push(Redaction {
                value: finding.value.to_owned(),
                placeholder: placeholder.clone(),
            });
        }
        replacements.push((finding.start, finding.end, placeholder));
    }
    let mut rewritten = String::with_capacity(text.len());
    let mut cursor = 0;
    let original = std::mem::take(text);
    for (start, end, placeholder) in replacements {
        rewritten.push_str(&original[cursor..start]);
        rewritten.push_str(&placeholder);
        cursor = end;
    }
    rewritten.push_str(&original[cursor..]);
    *text = rewritten;
    true
}

/// Inspects a decoded request. With `redact` the request is rewritten in
/// place before it is encoded for any upstream; the other actions leave it
/// untouched.
pub fn apply(policy: &Policy, key: &[u8; 32], request: &mut ChatRequest) -> Outcome {
    let mut outcome = Outcome {
        decision: Decision::Allow,
        counts: BTreeMap::new(),
        redactions: Vec::new(),
    };
    let mut allocator = Allocator {
        key,
        issued: HashMap::new(),
    };
    let redact = policy.action == Action::Redact;
    if let Some(system) = request.system.as_mut() {
        inspect_text(
            policy,
            redact,
            &mut allocator,
            &mut outcome.counts,
            &mut outcome.redactions,
            system,
        );
    }
    for message in &mut request.messages {
        let mut changed = false;
        for block in &mut message.content {
            let text: Option<&mut String> = match block {
                ContentBlock::Text(text) => Some(text),
                // Arguments are JSON source; a placeholder is JSON-safe, so
                // replacing the matched span keeps the document well-formed.
                ContentBlock::ToolCall { arguments, .. } => Some(arguments),
                ContentBlock::ToolResult { content, .. } => Some(content),
                _ => None,
            };
            let Some(text) = text else {
                continue;
            };
            changed |= inspect_text(
                policy,
                redact,
                &mut allocator,
                &mut outcome.counts,
                &mut outcome.redactions,
                text,
            );
        }
        if changed {
            message.text = message
                .content
                .iter()
                .filter_map(ContentBlock::as_text)
                .collect();
        }
    }
    if !outcome.counts.is_empty() {
        outcome.decision = match policy.action {
            Action::Warn => Decision::Warn,
            Action::Block => Decision::Block,
            Action::Redact => Decision::Redact,
        };
    }
    if !policy.restore {
        outcome.redactions.clear();
    }
    outcome
}

/// A dry run over one text: the categories and spans it would hit, plus the
/// placeholder each would get. Plaintext never leaves this result.
pub fn dry_run(policy: &Policy, key: &[u8; 32], text: &str) -> Vec<(Kind, usize, usize, String)> {
    let mut allocator = Allocator {
        key,
        issued: HashMap::new(),
    };
    detect(policy, text)
        .into_iter()
        .map(|finding| {
            (
                finding.kind,
                finding.start,
                finding.end,
                allocator.placeholder(finding.kind, finding.value),
            )
        })
        .collect()
}

/// Replaces placeholders with their original values. Values re-enter a
/// Rust string, so quoting is handled by the protocol encoder.
pub fn restore_text(text: &str, redactions: &[Redaction]) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    redactions.iter().fold(text.to_owned(), |text, redaction| {
        text.replace(&redaction.placeholder, &redaction.value)
    })
}

// String fields of a native Responses output item that carry model text.
const NATIVE_TEXT_FIELDS: [&str; 2] = ["text", "arguments"];

fn restore_native_item(value: &mut Value, redactions: &[Redaction]) {
    match value {
        Value::Object(map) => {
            for (name, field) in map.iter_mut() {
                if NATIVE_TEXT_FIELDS.contains(&name.as_str())
                    && let Some(text) = field.as_str()
                {
                    *field = Value::String(restore_text(text, redactions));
                } else {
                    restore_native_item(field, redactions);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_native_item(item, redactions);
            }
        }
        _ => {}
    }
}

/// Restores placeholders in a finished reply: answer text, tool-call
/// arguments and native Responses output text.
pub fn restore_response(response: &mut ChatResponse, redactions: &[Redaction]) {
    if redactions.is_empty() {
        return;
    }
    for block in &mut response.content {
        match block {
            ContentBlock::Text(text) => *text = restore_text(text, redactions),
            ContentBlock::ToolCall { arguments, .. } => {
                *arguments = restore_text(arguments, redactions)
            }
            _ => {}
        }
    }
    response.text = response
        .content
        .iter()
        .filter_map(ContentBlock::as_text)
        .collect();
    if let Some(output) = response.native_responses_output.as_mut() {
        for item in output {
            restore_native_item(item, redactions);
        }
    }
}

fn replace_all(redactions: &[Redaction], text: String) -> String {
    if !text.contains('<') {
        return text;
    }
    redactions.iter().fold(text, |text, redaction| {
        text.replace(&redaction.placeholder, &redaction.value)
    })
}

/// Appends a delta to `pending` and returns the part that can be sent.
fn push(redactions: &[Redaction], longest: usize, pending: &mut String, delta: &str) -> String {
    pending.push_str(delta);
    if let Some(position) = pending.rfind('<') {
        let tail = &pending[position..];
        if tail.len() < longest
            && redactions
                .iter()
                .any(|redaction| redaction.placeholder.starts_with(tail))
        {
            let head = pending[..position].to_owned();
            pending.drain(..position);
            return replace_all(redactions, head);
        }
    }
    replace_all(redactions, std::mem::take(pending))
}

/// An empty restored text carries no event.
trait IntoEvent {
    fn into_event<T>(self, wrap: impl FnOnce(String) -> T) -> Option<T>;
}

impl IntoEvent for String {
    fn into_event<T>(self, wrap: impl FnOnce(String) -> T) -> Option<T> {
        (!self.is_empty()).then(|| wrap(self))
    }
}

/// Stream-side restoration. A placeholder can be split across two upstream
/// frames, so the tail of the text that could still start a placeholder is
/// held back until the next frame or the terminal frame settles it.
pub struct Restorer {
    longest: usize,
    redactions: Vec<Redaction>,
    pending_text: String,
    /// Tool-call argument tails, per tool-call index. Arguments are a JSON
    /// document assembled from deltas, so a tail is released before the
    /// call's closing event.
    pending_arguments: BTreeMap<usize, String>,
}

impl Restorer {
    /// `None` when there is nothing to restore.
    pub fn new(redactions: &[Redaction]) -> Option<Self> {
        if redactions.is_empty() {
            return None;
        }
        Some(Self {
            longest: redactions
                .iter()
                .map(|redaction| redaction.placeholder.len())
                .max()
                .unwrap_or(0),
            redactions: redactions.to_vec(),
            pending_text: String::new(),
            pending_arguments: BTreeMap::new(),
        })
    }

    fn restore_arguments(&mut self, index: usize, delta: &str) -> Option<StreamEvent> {
        let pending = self.pending_arguments.entry(index).or_default();
        push(&self.redactions, self.longest, pending, delta)
            .into_event(|arguments| StreamEvent::ToolCallDelta { index, arguments })
    }

    /// Releases the tail held back for one tool call, if any.
    fn settle_argument(&mut self, index: usize) -> Vec<StreamEvent> {
        let Some(mut tail) = self.pending_arguments.remove(&index) else {
            return Vec::new();
        };
        replace_all(&self.redactions, std::mem::take(&mut tail))
            .into_event(|arguments| StreamEvent::ToolCallDelta { index, arguments })
            .into_iter()
            .collect()
    }

    /// Restores one upstream event. The result is empty when the event
    /// produced nothing sendable yet (its text is held back as a possible
    /// placeholder prefix) and holds two events when an argument tail has to
    /// precede the call's closing event.
    pub fn restore_event(&mut self, event: StreamEvent) -> Vec<StreamEvent> {
        match event {
            StreamEvent::Delta(text) => push(
                &self.redactions,
                self.longest,
                &mut self.pending_text,
                &text,
            )
            .into_event(StreamEvent::Delta)
            .into_iter()
            .collect(),
            StreamEvent::Content(ContentBlock::Text(text)) => push(
                &self.redactions,
                self.longest,
                &mut self.pending_text,
                &text,
            )
            .into_event(|text| StreamEvent::Content(ContentBlock::Text(text)))
            .into_iter()
            .collect(),
            StreamEvent::ToolCallDelta { index, arguments } => self
                .restore_arguments(index, &arguments)
                .into_iter()
                .collect(),
            // The call's argument document ends here: a tail still held back
            // is no placeholder, so it goes out before the closing event.
            StreamEvent::ToolCallEnd { index } => {
                let mut events = self.settle_argument(index);
                events.push(StreamEvent::ToolCallEnd { index });
                events
            }
            // A complete call arrives in one event with whole JSON.
            StreamEvent::Content(ContentBlock::ToolCall {
                id,
                name,
                arguments,
            }) => vec![StreamEvent::Content(ContentBlock::ToolCall {
                id,
                name,
                arguments: restore_text(&arguments, &self.redactions),
            })],
            other => vec![other],
        }
    }

    /// Releases every held-back tail: text that was still a possible
    /// placeholder prefix and argument tails of calls the upstream closed
    /// without an end event.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let restored = replace_all(&self.redactions, std::mem::take(&mut self.pending_text));
        if !restored.is_empty() {
            events.push(StreamEvent::Delta(restored));
        }
        for (index, tail) in std::mem::take(&mut self.pending_arguments) {
            let restored = replace_all(&self.redactions, tail);
            if !restored.is_empty() {
                events.push(StreamEvent::ToolCallDelta {
                    index,
                    arguments: restored,
                });
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Role;

    fn policy_with(action: Action) -> Policy {
        policy(&HashMap::from([
            ("privacy_enabled".to_owned(), Value::Bool(true)),
            (
                "privacy_action".to_owned(),
                Value::String(action_name(action)),
            ),
        ]))
        .unwrap()
    }

    fn action_name(action: Action) -> String {
        match action {
            Action::Warn => "warn",
            Action::Block => "block",
            Action::Redact => "redact",
        }
        .to_owned()
    }

    fn decision_of(action: Action) -> Decision {
        match action {
            Action::Warn => Decision::Warn,
            Action::Block => Decision::Block,
            Action::Redact => Decision::Redact,
        }
    }

    fn request_with(text: &str) -> ChatRequest {
        let mut request = ChatRequest::default();
        request.messages = vec![crate::protocol::Message::new(Role::User, text)];
        request
    }

    #[test]
    fn protection_is_off_by_default_and_switches_off() {
        assert!(policy(&HashMap::new()).is_none());
        assert!(
            policy(&HashMap::from([(
                "privacy_enabled".to_owned(),
                Value::Bool(false)
            )]))
            .is_none()
        );
    }

    #[test]
    fn redact_replaces_each_value_once_and_restore_brings_it_back() {
        let mut request = request_with(
            "Mail me at Jane.Doe@Example.com or call +1 (415) 555-2671. Card 4111-1111-1111-1111. ID 11010519491231002X. 手机 13812345678。",
        );
        request
            .messages
            .push(crate::protocol::Message::with_content(
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    call_id: "call_1".into(),
                    name: None,
                    content: "token=9f8e7d6c5b4a3210".into(),
                    is_error: false,
                }],
            ));
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        let outcome = apply(&policy, &key, &mut request);
        assert_eq!(outcome.decision, Decision::Redact);
        let text = &request.messages[0].content[0];
        let ContentBlock::Text(text) = text else {
            panic!("text block");
        };
        assert!(!text.contains("Jane.Doe"), "{text}");
        assert!(!text.contains("415"), "{text}");
        assert!(!text.contains("4111"), "{text}");
        assert!(!text.contains("13812345678"), "{text}");
        assert!(text.contains("<email_"), "{text}");
        assert!(text.contains("<payment_card_"), "{text}");
        assert!(text.contains("<cn_mobile_"), "{text}");
        assert_eq!(outcome.counts[&Kind::IdCard], 1, "{text}");
        assert!(
            !request.messages[0].text.contains("Jane"),
            "aggregate text is rewritten too"
        );
        let ContentBlock::ToolResult { content, .. } = &request.messages[1].content[0] else {
            panic!("tool result");
        };
        assert!(content.starts_with("token=<common_secret_"), "{content}");
        let restored = restore_text(text, &outcome.redactions);
        assert!(restored.contains("Jane.Doe@Example.com"), "{restored}");
        assert!(restored.contains("+1 (415) 555-2671"), "{restored}");
        assert!(restored.contains("13812345678"), "{restored}");
    }

    #[test]
    fn one_value_keeps_one_placeholder_across_turns_and_keys_differ() {
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        let placeholder = |text: &str| {
            let mut request = request_with(text);
            let outcome = apply(&policy, &key, &mut request);
            outcome.redactions[0].placeholder.clone()
        };
        let first = placeholder("a@b.com");
        assert_eq!(first, placeholder("contact a@b.com now"));
        assert_ne!(first, placeholder("c@d.com"));
        let mut request = request_with("a@b.com a@b.com");
        let outcome = apply(&policy, &key, &mut request);
        assert_eq!(outcome.redactions.len(), 1);
        assert_eq!(outcome.counts[&Kind::Email], 2);
        assert_eq!(
            restore_text(&request.messages[0].text, &outcome.redactions),
            "a@b.com a@b.com"
        );
    }

    #[test]
    fn placeholders_are_not_redacted_again() {
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        let mut request = request_with("a@b.com");
        let placeholder = apply(&policy, &key, &mut request).redactions[0]
            .placeholder
            .clone();
        let mut replay = request_with(&placeholder);
        let outcome = apply(&policy, &key, &mut replay);
        assert_eq!(outcome.decision, Decision::Allow);
        assert_eq!(replay.messages[0].text, placeholder);
    }

    #[test]
    fn warn_and_block_count_without_rewriting() {
        let original = "Reach me at a@b.com.";
        for action in [Action::Warn, Action::Block] {
            let mut request = request_with(original);
            let outcome = apply(
                &policy_with(action),
                &placeholder_key(&[7; 32]),
                &mut request,
            );
            assert_eq!(outcome.decision, decision_of(action));
            assert_eq!(request.messages[0].text, original);
            assert!(outcome.redactions.is_empty());
            assert_eq!(
                outcome.block_message(),
                "request blocked by the privacy policy: email (1)"
            );
            assert_eq!(outcome.warning_summary(), "emailx1");
        }
    }

    #[test]
    fn allowlist_and_disabled_kinds_skip_matches() {
        let settings = |extra: &[(&str, Value)]| {
            let mut map: HashMap<String, Value> = HashMap::from([
                ("privacy_enabled".to_owned(), Value::Bool(true)),
                ("privacy_action".to_owned(), Value::String("redact".into())),
            ]);
            for (key, value) in extra {
                map.insert((*key).to_owned(), value.clone());
            }
            policy(&map).unwrap()
        };
        let key = placeholder_key(&[7; 32]);
        let allowed = settings(&[(
            "privacy_allowlist",
            serde_json::json!(["Example.com", "10.0.0.0/8", "203.0.113.9"]),
        )]);
        let mut request = request_with(
            "a@example.com b@corp.example.com c@other.com http://example.com/x http://10.1.2.3/ 10.0.0.5 203.0.113.9",
        );
        let outcome = apply(&allowed, &key, &mut request);
        assert_eq!(outcome.counts[&Kind::Email], 1, "{:?}", outcome.counts);
        assert_eq!(outcome.counts.get(&Kind::Url), None, "{:?}", outcome.counts);
        assert_eq!(
            outcome.counts.get(&Kind::IpAddress),
            None,
            "{:?}",
            outcome.counts
        );
        let every = settings(&[("privacy_kinds", serde_json::json!([]))]);
        let mut request = request_with("a@b.com 13812345678");
        let outcome = apply(&every, &key, &mut request);
        assert_eq!(
            outcome.counts.len(),
            2,
            "an empty list enables every category"
        );
        let url_only = settings(&[("privacy_kinds", serde_json::json!(["url"]))]);
        let mut request = request_with("a@b.com https://example.com/");
        let outcome = apply(&url_only, &key, &mut request);
        assert_eq!(outcome.counts.len(), 1);
        assert_eq!(outcome.counts[&Kind::Url], 1);
        let custom = settings(&[(
            "privacy_custom_rules",
            serde_json::json!([{"kind": "account", "pattern": r"(?i)ticket\s*#(?P<value>\d{6,})"}]),
        )]);
        let mut request = request_with("ticket #483920");
        let outcome = apply(&custom, &key, &mut request);
        assert_eq!(outcome.counts[&Kind::Account], 1);
        let placeholder = request.messages[0].text.strip_prefix("ticket #").unwrap();
        assert_eq!(placeholder, outcome.redactions[0].placeholder);
        assert_eq!(
            restore_text(&request.messages[0].text, &outcome.redactions),
            "ticket #483920"
        );
    }

    #[test]
    fn secrets_need_entropy_and_digits() {
        let settings = HashMap::from([
            ("privacy_enabled".to_owned(), Value::Bool(true)),
            (
                "privacy_kinds".to_owned(),
                serde_json::json!(["common_secret"]),
            ),
        ]);
        let policy = policy(&settings).unwrap();
        let key = placeholder_key(&[7; 32]);
        for text in [
            "api_key=YOUR_API_KEY_HERE",
            "token=process.env.API_KEY",
            "api_key: abcdefghijklmnop",
            "get_secret()",
        ] {
            let mut request = request_with(text);
            let outcome = apply(&policy, &key, &mut request);
            assert_eq!(outcome.decision, Decision::Allow, "{text}");
        }
        for text in [
            "api_key=7f3b9c2e1d8a4b60",
            "Authorization: Bearer 7f3b9c2e1d8a4b609ca1",
            "client_secret: 7f3b9c2e1d8a4b60",
        ] {
            let mut request = request_with(text);
            let outcome = apply(&policy, &key, &mut request);
            assert_eq!(outcome.decision, Decision::Redact, "{text}");
            assert!(!request.messages[0].text.contains("7f3b9c2e"), "{text}");
        }
    }

    #[test]
    fn login_passwords_in_english_and_chinese_prose_are_redacted_whole() {
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        // Every sensitive value is replaced as a whole, so restoring the
        // text gives the original back exactly.
        for original in [
            "密码是 abc123，请登录",
            "账号 alice，密码：Tr0ub4dor&3！",
            "登录密码hunter2",
            "密码为 \"hunter2\"",
            "验证码：123456。",
            "password=Zq7Lm2Xv9Rt4Wb8N",
            "passphrase: 'correct horse battery'",
        ] {
            let mut request = request_with(original);
            let outcome = apply(&policy, &key, &mut request);
            assert_eq!(outcome.decision, Decision::Redact, "{original}");
            assert!(
                request.messages[0].text.contains("<common_secret_"),
                "{original} -> {}",
                request.messages[0].text
            );
            assert_eq!(
                restore_text(&request.messages[0].text, &outcome.redactions),
                original,
                "restored text differs"
            );
        }
        // Prose about a password, templates and code references carry no
        // value.
        for text in [
            "The password is not stored here",
            "修改密码后请重新登录",
            "password: ${DB_PASS}",
            "password: <enter yours>",
            "password = os.environ[\"PASS\"]",
            "password: changeme",
        ] {
            let mut request = request_with(text);
            let outcome = apply(&policy, &key, &mut request);
            assert_eq!(outcome.decision, Decision::Allow, "{text}");
        }
    }

    #[test]
    fn urls_keep_sentence_punctuation_out_of_the_span() {
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        for original in [
            "登录 https://example.com/login，账号 alice",
            "访问https://example.com/login后告诉我",
            "See https://example.com/a?b=1, then reply.",
            "读 https://example.com/wiki/Foo_(bar) 这一页",
        ] {
            let mut request = request_with(original);
            let outcome = apply(&policy, &key, &mut request);
            assert_eq!(outcome.counts.get(&Kind::Url), Some(&1), "{original}");
            let restored = restore_text(&request.messages[0].text, &outcome.redactions);
            assert_eq!(restored, original);
            let url = outcome.redactions[0].value.as_str();
            assert!(
                url.starts_with("https://example.com/")
                    && !url.ends_with(['，', ',', '.', '后', ' ']),
                "{original} -> {url}"
            );
            // An address a tool call receives is the exact value.
            assert!(
                !request.messages[0].text.contains("example.com"),
                "{original}"
            );
        }
    }

    #[test]
    fn disabled_restore_keeps_placeholders_in_the_reply() {
        let settings = HashMap::from([
            ("privacy_enabled".to_owned(), Value::Bool(true)),
            ("privacy_restore".to_owned(), Value::Bool(false)),
        ]);
        let policy = policy(&settings).unwrap();
        let mut request = request_with("a@b.com");
        let outcome = apply(&policy, &placeholder_key(&[7; 32]), &mut request);
        assert_eq!(outcome.decision, Decision::Redact);
        assert!(outcome.redactions.is_empty());
    }

    #[test]
    fn validator_rejects_false_positives() {
        assert!(valid_payment_card("4111-1111-1111-1111"));
        assert!(valid_payment_card("4111 1111 1111 1111"));
        assert!(!valid_payment_card("4111-1111-1111-1112"));
        assert!(!valid_payment_card("41111111111111111111"));
        assert!(!valid_payment_card("4111 11 1111 1111 1111"));
        assert!(decimal_digits("a1b2") == b"12");
        assert!(valid_id_card("11010519491231002X"));
        assert!(!valid_id_card("110105194912310021"));
        assert!(valid_iban("DE44 5001 0517 5407 3249 31"));
        assert!(!valid_iban("DE44 5001 0517 5407 3249 32"));
        assert!(!valid_iban("GB82 WEST 1234 5698 7654 33"));
        assert_eq!(
            url_host("https://user:pw@example.com:8443/a?b"),
            Some("example.com")
        );
        assert_eq!(url_host("https://example.com.:8443/a"), Some("example.com"));
        assert_eq!(url_host("http://[::1]:5000/x"), Some("::1"));
        assert_eq!(url_host("https://example.com"), Some("example.com"));
        assert_eq!(url_host("ftp://example.com"), None);
    }

    #[test]
    fn restorer_joins_placeholders_split_across_frames() {
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        let mut request = request_with("a@b.com 1.2.3.4");
        let redactions = apply(&policy, &key, &mut request).redactions;
        let placeholder = redactions[0].placeholder.clone();
        // Split the placeholder across frames, including a split right after
        // the opening angle bracket.
        let text = format!("send to {placeholder} today");
        let split = text.find('<').unwrap() + 1;
        let mut restorer = Restorer::new(&redactions).unwrap();
        let mut out = String::new();
        for delta in [
            &text[..split],
            &text[split..split + 12],
            &text[split + 12..],
        ] {
            for event in restorer.restore_event(StreamEvent::Delta(delta.to_owned())) {
                let StreamEvent::Delta(delta) = event else {
                    panic!("unexpected {event:?}");
                };
                out.push_str(&delta);
            }
        }
        for event in restorer.finish() {
            let StreamEvent::Delta(tail) = event else {
                panic!("unexpected {event:?}");
            };
            out.push_str(&tail);
        }
        assert_eq!(out, "send to a@b.com today");
    }

    #[test]
    fn restorer_releases_argument_tails_before_the_call_ends() {
        let policy = policy_with(Action::Redact);
        let key = placeholder_key(&[7; 32]);
        let mut request = request_with("a@b.com");
        let redactions = apply(&policy, &key, &mut request).redactions;
        let placeholder = &redactions[0].placeholder;
        // The call's arguments arrive as deltas whose last one ends in the
        // opening bracket of a possible placeholder.
        let mut restorer = Restorer::new(&redactions).unwrap();
        let first = restorer.restore_event(StreamEvent::ToolCallDelta {
            index: 0,
            arguments: format!("{{\"to\":\"{placeholder}\"}}"),
        });
        assert_eq!(
            first,
            vec![StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "{\"to\":\"a@b.com\"}".into()
            }]
        );
        let held = restorer.restore_event(StreamEvent::ToolCallDelta {
            index: 0,
            arguments: "{\"q\":\"<".into(),
        });
        // The text before the bracket goes out; only the bracket waits.
        assert_eq!(
            held,
            vec![StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "{\"q\":\"".into()
            }]
        );
        assert_eq!(
            restorer.restore_event(StreamEvent::ToolCallEnd { index: 0 }),
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    arguments: "<".into()
                },
                StreamEvent::ToolCallEnd { index: 0 },
            ]
        );
        assert!(restorer.finish().is_empty());
    }

    #[test]
    fn restorer_holds_only_a_real_placeholder_prefix() {
        let redactions = vec![Redaction {
            placeholder: "<email_0123456789abcdef>".into(),
            value: "a@b.com".into(),
        }];
        let mut restorer = Restorer::new(&redactions).unwrap();
        // A bare angle bracket is held back until the next frame proves it
        // is not a placeholder.
        assert!(
            restorer
                .restore_event(StreamEvent::Delta("<".into()))
                .is_empty()
        );
        assert_eq!(
            restorer.restore_event(StreamEvent::Delta("b>".into())),
            vec![StreamEvent::Delta("<b>".into())]
        );
        // Text without a bracket goes straight through.
        assert_eq!(
            restorer.restore_event(StreamEvent::Delta("hello".into())),
            vec![StreamEvent::Delta("hello".into())]
        );
    }

    #[test]
    fn restore_response_handles_text_arguments_and_native_output() {
        let redactions = vec![Redaction {
            placeholder: "<email_0123456789abcdef>".into(),
            value: "a@b.com".into(),
        }];
        let mut response = ChatResponse::from_content(
            "r".into(),
            "m".into(),
            vec![
                ContentBlock::Text("reply <email_0123456789abcdef>".into()),
                ContentBlock::ToolCall {
                    id: "c".into(),
                    name: "send".into(),
                    arguments: "{\"to\":\"<email_0123456789abcdef>\"}".into(),
                },
            ],
            crate::protocol::FinishReason::ToolUse,
            1,
            1,
        );
        response.native_responses_output = Some(vec![serde_json::json!({
            "type": "message",
            "content": [{"type": "output_text", "text": "hi <email_0123456789abcdef>"}]
        })]);
        restore_response(&mut response, &redactions);
        assert_eq!(response.text, "reply a@b.com");
        let ContentBlock::ToolCall { arguments, .. } = &response.content[1] else {
            panic!("tool call");
        };
        assert_eq!(arguments, "{\"to\":\"a@b.com\"}");
        assert_eq!(
            response.native_responses_output.unwrap()[0]["content"][0]["text"],
            "hi a@b.com"
        );
    }
}
