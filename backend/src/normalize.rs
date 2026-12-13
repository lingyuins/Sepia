//! Server-side validation and reference lookup for model-name normalization.
//!
//! Mirrors `frontend/src/model-normalize.ts` `validateNormalizeRules` (itself
//! a port of octopus `modelnormalize.ValidateRules`). The console validates
//! before saving, but `POST /api/v1/settings` and the MCP `set_normalize_rules`
//! tool must enforce the SAME contract at the storage boundary — a bad rule
//! set would otherwise corrupt plaza family grouping and the AI route
//! generation family hints for every browser.
//!
//! Catalog lookup and validation share the same compiled rules. Channel
//! identifiers, routing and request records always use the original names.
//!
//! Known deliberate divergence: regex rules compile with the Rust `regex`
//! crate (no lookaround/backreferences), so a JS-valid pattern using those
//! features is rejected here. The frontend already documents save-time
//! validation as authoritative.

use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// The three workspace-setting keys holding the rule lists.
pub const PREFIXES_KEY: &str = "model_normalize_router_prefixes";
pub const SUFFIXES_KEY: &str = "model_normalize_functional_suffixes";
pub const MAPPINGS_KEY: &str = "model_normalize_explicit_mappings";

pub fn is_normalize_key(key: &str) -> bool {
    matches!(key, PREFIXES_KEY | SUFFIXES_KEY | MAPPINGS_KEY)
}

/// Tokens that identify model families, capabilities or execution modes.
/// A cleanup suffix containing one of them would merge distinct models
/// (gpt-4o-mini into gpt-4o), so validation rejects such suffixes.
/// Keep in sync with `PROTECTED_MODEL_TOKENS` in model-normalize.ts.
const PROTECTED_MODEL_TOKENS: &[&str] = &[
    "air",
    "audio",
    "base",
    "chat",
    "coder",
    "embed",
    "embedding",
    "fast",
    "flash",
    "image",
    "instruct",
    "large",
    "lite",
    "max",
    "medium",
    "mini",
    "micro",
    "nano",
    "non-reasoning",
    "omni",
    "plus",
    "pro",
    "reasoning",
    "rerank",
    "reranker",
    "search",
    "searching",
    "small",
    "think",
    "thinking",
    "tiny",
    "turbo",
    "tts",
    "video",
    "vision",
    "vl",
    "big",
    "preview",
    "beta",
    "8k",
    "16k",
    "32k",
    "64k",
    "128k",
    "192k",
    "256k",
    "512k",
];

/// Builtin router prefixes — keep in sync with `BUILTIN_ROUTER_PREFIXES` in
/// model-normalize.ts. Empty rule lists fall back to these at display time,
/// so mapping stability/conflict checks must evaluate against them too.
const BUILTIN_ROUTER_PREFIXES: &[&str] = &[
    "dmxapi-",
    "dmxapl-",
    "agent-",
    "openai-",
    "anthropic-",
    "aihub-",
    "aihubmix-",
    "ahm-",
    "bai-",
    "auto-",
    "group-",
    "copilot-",
    "kilo-auto-",
    "cc-",
    "cloudflare-",
    "deepinfra-",
    "siliconflow-",
    "nvidia-",
    "zai-",
    "xiaomi-",
    "mm-",
    "\\[[^\\]]+\\]-?",
];

/// Builtin functional suffixes — keep in sync with
/// `BUILTIN_FUNCTIONAL_SUFFIXES` in model-normalize.ts.
const BUILTIN_FUNCTIONAL_SUFFIXES: &[&str] = &[
    "-cc",
    "-free",
    "-:free",
    "-(free)",
    "-vip",
    "-ssvip",
    "-latest",
    "-guan",
    "-all",
    "-:batch",
    "-\\d+off",
    "-\\d{8}",
    "-\\d{4}-\\d{2}-\\d{2}",
];

#[derive(Debug, Clone, Default)]
pub struct NormalizeRules {
    pub router_prefixes: Vec<String>,
    pub functional_suffixes: Vec<String>,
    pub explicit_mappings: Vec<(String, String)>,
}

/// Reads one rule list out of a settings map. Absent keys mean "keep the
/// stored value" for callers merging an update; the validator itself treats
/// absent lists as empty (the runtime falls back to builtins at display time).
pub fn rules_from_settings(settings: &HashMap<String, Value>) -> Result<NormalizeRules, String> {
    let strings = |key: &str| -> Result<Vec<String>, String> {
        match settings.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("{key} must be an array of strings"))
                })
                .collect(),
            Some(_) => Err(format!("{key} must be an array of strings")),
        }
    };
    let mappings = match settings.get(MAPPINGS_KEY) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut mappings = Vec::new();
            for item in items {
                let variant = item.get("variant").and_then(Value::as_str).ok_or_else(|| {
                    format!("{MAPPINGS_KEY} entries need variant and canonical strings")
                })?;
                let canonical = item
                    .get("canonical")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        format!("{MAPPINGS_KEY} entries need variant and canonical strings")
                    })?;
                mappings.push((variant.to_string(), canonical.to_string()));
            }
            mappings
        }
        Some(_) => return Err(format!("{MAPPINGS_KEY} must be an array of objects")),
    };
    Ok(NormalizeRules {
        router_prefixes: strings(PREFIXES_KEY)?,
        functional_suffixes: strings(SUFFIXES_KEY)?,
        explicit_mappings: mappings,
    })
}

/// Validates a candidate rule set. `Err` carries a human-readable reason safe
/// to return on the wire (400 / tool error). Mirrors the frontend validator's
/// checks in the same order.
pub fn validate(rules: &NormalizeRules) -> Result<(), String> {
    let mut seen_prefixes: HashSet<String> = HashSet::new();
    for (index, raw) in rules.router_prefixes.iter().enumerate() {
        let prefix = raw.trim();
        if prefix.is_empty() {
            return Err(format!("router prefix {} must not be empty", index + 1));
        }
        if prefix.contains('/') {
            return Err(format!("router prefix '{prefix}' must not contain '/'"));
        }
        if is_regex_rule(prefix) {
            if compile_regex(prefix, true).is_none() {
                return Err(format!("router prefix '{prefix}' is not a valid regex"));
            }
        } else if !"-/.:_])".contains(prefix.chars().last().unwrap()) {
            return Err(format!(
                "router prefix '{prefix}' must end with a separator (- / . : _ ] )"
            ));
        }
        if !seen_prefixes.insert(prefix.to_lowercase()) {
            return Err(format!("duplicate router prefix '{prefix}'"));
        }
    }
    for (index, raw) in rules.functional_suffixes.iter().enumerate() {
        let suffix = raw.trim();
        if suffix.is_empty() {
            return Err(format!("functional suffix {} must not be empty", index + 1));
        }
        if suffix.contains(['/', '\r', '\n', '\t']) {
            return Err(format!(
                "functional suffix '{suffix}' must not contain path or control characters"
            ));
        }
        let lower = suffix.to_lowercase();
        if lower.contains("\\d") && lower.contains(['k', 'm']) {
            return Err(format!(
                "functional suffix '{suffix}' looks like a context size and would merge distinct models"
            ));
        }
        if is_regex_rule(suffix) && compile_regex(suffix, false).is_none() {
            return Err(format!("functional suffix '{suffix}' is not a valid regex"));
        }
        let fragment = suffix_semantic_fragment(suffix);
        for token in fragment
            .to_lowercase()
            .split(['-', '.', '_', ':', '@', '(', ')', '[', ']'])
        {
            if !token.is_empty() && PROTECTED_MODEL_TOKENS.contains(&token) {
                return Err(format!(
                    "functional suffix '{suffix}' contains protected model token '{token}'"
                ));
            }
        }
    }
    let normalizer = ModelNormalizer::without_mappings(rules);
    let mut mappings_by_key: HashMap<String, String> = HashMap::new();
    for (index, (raw_variant, raw_canonical)) in rules.explicit_mappings.iter().enumerate() {
        let variant = raw_variant.trim();
        let canonical = raw_canonical.trim().to_lowercase();
        if variant.is_empty() || canonical.is_empty() {
            return Err(format!("explicit mapping {} must not be empty", index + 1));
        }
        if canonical.contains(['/', '[', ']']) || canonical.chars().any(char::is_whitespace) {
            return Err(format!(
                "mapping canonical '{canonical}' must be a bare model id (no path, brackets or whitespace)"
            ));
        }
        // Stability: normalizing the canonical name with the candidate rules
        // must be a fixed point, or the mapping would never be reachable.
        let (_, without_explicit) = normalizer.stripped_names(&canonical);
        if without_explicit != canonical {
            return Err(format!(
                "mapping canonical '{canonical}' is unstable: the rules would rewrite it to '{without_explicit}'"
            ));
        }
        let (router_base, base) = normalizer.stripped_names(variant);
        for key in [dot_dash_key(&router_base), dot_dash_key(&base)] {
            if key.is_empty() {
                return Err(format!("explicit mapping {} must not be empty", index + 1));
            }
            if let Some(previous) = mappings_by_key.get(&key)
                && previous != &canonical
            {
                return Err(format!(
                    "mapping conflict on '{key}': '{previous}' vs '{canonical}'"
                ));
            }
            mappings_by_key.insert(key, canonical.clone());
        }
    }
    Ok(())
}

/// A rule is an explicit regex only when it contains regex metacharacters
/// (backslash, { } * + ? |). Bare letters stay literal.
fn is_regex_rule(rule: &str) -> bool {
    rule.contains(['\\', '{', '}', '*', '+', '?', '|'])
}

/// Compiles an anchored rule pattern; `prefix` anchors at the start, suffixes
/// at the end. Wrapped in a group so every '|' branch shares the anchor.
fn compile_regex(pattern: &str, prefix: bool) -> Option<regex::Regex> {
    let wrapped = if prefix {
        format!("^(?:{pattern})")
    } else {
        format!("(?:{pattern})$")
    };
    RegexBuilder::new(&wrapped)
        .case_insensitive(true)
        .build()
        .ok()
}

fn dot_dash_key(value: &str) -> String {
    value.trim().to_lowercase().replace('-', ".")
}

struct Rule {
    text: String,
    regex: Option<Regex>,
    at_regex: Option<Regex>,
}

fn compile_rules(custom: &[String], defaults: &[&str], prefix: bool) -> Vec<Rule> {
    let compile = |value: &str| {
        let text = value.trim();
        let regex = if is_regex_rule(text) {
            compile_regex(text, prefix)
        } else {
            None
        };
        let at_regex = if !prefix && regex.is_some() && text.starts_with("-@") {
            compile_regex(&text[1..], false)
        } else {
            None
        };
        Rule {
            text: text.to_string(),
            regex,
            at_regex,
        }
    };
    if custom.is_empty() {
        defaults.iter().map(|text| compile(text)).collect()
    } else {
        custom.iter().map(|text| compile(text)).collect()
    }
}

pub(crate) struct ModelNormalizer {
    prefixes: Vec<Rule>,
    suffixes: Vec<Rule>,
    full: HashMap<String, String>,
    bases: HashMap<String, String>,
}

impl ModelNormalizer {
    fn without_mappings(rules: &NormalizeRules) -> Self {
        Self {
            prefixes: compile_rules(&rules.router_prefixes, BUILTIN_ROUTER_PREFIXES, true),
            suffixes: compile_rules(
                &rules.functional_suffixes,
                BUILTIN_FUNCTIONAL_SUFFIXES,
                false,
            ),
            full: HashMap::new(),
            bases: HashMap::new(),
        }
    }

    pub(crate) fn new(rules: &NormalizeRules) -> Self {
        let mut normalizer = Self::without_mappings(rules);
        for (variant, canonical) in &rules.explicit_mappings {
            let (router, base) = normalizer.stripped_names(variant);
            let canonical = canonical.trim().to_lowercase();
            normalizer
                .full
                .entry(dot_dash_key(&router))
                .or_insert_with(|| canonical.clone());
            normalizer
                .bases
                .entry(dot_dash_key(&base))
                .or_insert(canonical);
        }
        normalizer
    }

    fn stripped_names(&self, name: &str) -> (String, String) {
        let router = strip_path_and_router_prefix(name.trim(), &self.prefixes).to_lowercase();
        let base = strip_functional_suffixes(&router, &self.suffixes);
        (router, base.trim().to_string())
    }

    /// A dated snapshot may have its own price even when it shares a family
    /// with the base, so keep the spelling before suffix removal too.
    pub(crate) fn names(&self, name: &str) -> (String, String) {
        let (router, base) = self.stripped_names(name);
        let canonical = self
            .full
            .get(&dot_dash_key(&router))
            .or_else(|| self.bases.get(&dot_dash_key(&base)));
        (router, canonical.cloned().unwrap_or(base))
    }
}

fn char_len(value: &str) -> usize {
    value.chars().count()
}

fn skip_chars(value: &str, count: usize) -> String {
    value.chars().skip(count).collect()
}

fn take_chars(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
}

fn ends_with_alphanumeric(value: &str) -> bool {
    value
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric())
}

/// Keeps the segment after the last '/', then removes one known router prefix
/// (case-insensitive). Mirrors `stripPathAndRouterPrefix`.
fn strip_path_and_router_prefix(name: &str, prefixes: &[Rule]) -> String {
    let mut result = match name.rfind('/') {
        Some(index) => name[index + 1..].to_string(),
        None => name.to_string(),
    };
    let lower = result.to_lowercase();
    for rule in prefixes {
        let prefix = rule.text.as_str();
        if prefix.is_empty() {
            continue;
        }
        if is_regex_rule(prefix) {
            if let Some(re) = &rule.regex
                && let Some(found) = re.find(&lower)
            {
                let matched = char_len(&lower[..found.end()]);
                if matched > 0 && matched < char_len(&result) {
                    result = skip_chars(&result, matched);
                    break;
                }
            }
            continue;
        }
        let prefix_lower = prefix.to_lowercase();
        if lower.starts_with(&prefix_lower) {
            result = skip_chars(&result, char_len(prefix));
            break;
        }
        if let Some(base) = prefix.strip_suffix('-')
            && !base.is_empty()
            && !ends_with_alphanumeric(base)
            && lower.starts_with(&base.to_lowercase())
        {
            let stripped = skip_chars(&result, char_len(base));
            result = stripped.trim_start_matches('-').to_string();
            break;
        }
    }
    result
}

/// Loops until no suffix matches. Mirrors `stripFunctionalSuffixes` +
/// `matchSuffixCandidate`: literal as-is / '-:' / '-(' forms, then regex
/// as-is / '-@' forms anchored at the end, with an empty-match guard.
fn strip_functional_suffixes(name: &str, suffixes: &[Rule]) -> String {
    let mut result = name.to_string();
    loop {
        let lower = result.to_lowercase();
        let mut matched = 0usize;
        for rule in suffixes {
            let n = match_suffix_candidate(&lower, rule);
            if n > 0 && char_len(&result) > n {
                matched = n;
                break;
            }
        }
        if matched == 0 {
            return result;
        }
        result = take_chars(&result, char_len(&result) - matched);
    }
}

fn match_suffix_candidate(lower: &str, rule: &Rule) -> usize {
    let suffix = rule.text.as_str();
    let mut literals = vec![suffix.to_lowercase()];
    if suffix.starts_with("-:") {
        // '-:free' also matches ':free' — slice(1) keeps the colon.
        literals.push(suffix[1..].to_lowercase());
    }
    if suffix.starts_with("-(") && suffix.ends_with(')') {
        literals.push(suffix[1..].to_lowercase());
    }
    for candidate in literals {
        if !candidate.is_empty()
            && lower.ends_with(&candidate)
            && char_len(lower) > char_len(&candidate)
        {
            return char_len(&candidate);
        }
    }
    for re in rule.regex.iter().chain(&rule.at_regex) {
        if let Some(found) = re.find(lower) {
            let start = char_len(&lower[..found.start()]);
            if start < char_len(lower) {
                return char_len(lower) - start;
            }
        }
    }
    0
}

/// The semantic fragment of a suffix after removing regex scaffolding, so
/// protected-token checks see the words a regex would actually strip.
fn suffix_semantic_fragment(value: &str) -> String {
    let mut fragment = value.trim().trim_start_matches('-').to_string();
    if is_regex_rule(&fragment) {
        fragment = fragment
            .replace("\\d", "")
            .replace("\\w", "")
            .replace(['{', '}', '+', '*', '?'], "")
            .replace('|', "-");
    }
    fragment
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(prefixes: &[&str], suffixes: &[&str], mappings: &[(&str, &str)]) -> NormalizeRules {
        NormalizeRules {
            router_prefixes: prefixes.iter().map(|s| s.to_string()).collect(),
            functional_suffixes: suffixes.iter().map(|s| s.to_string()).collect(),
            explicit_mappings: mappings
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        }
    }

    #[test]
    fn builtin_style_rules_pass() {
        let rules = rules(
            &["dmxapi-", "agent-", "\\[[^\\]]+\\]-?"],
            &["-cc", "-free", "-:free", "-(free)", "-\\d+off", "-\\d{8}"],
            &[("kimi-k2.5-cc", "kimi-k2.5")],
        );
        validate(&rules).unwrap();
    }

    #[test]
    fn protected_tokens_and_context_sizes_are_rejected() {
        assert!(validate(&rules(&[], &["-mini"], &[])).is_err());
        assert!(validate(&rules(&[], &["-thinking"], &[])).is_err());
        assert!(validate(&rules(&[], &["-\\d+k"], &[])).is_err());
        // The regex scaffolding must not hide the protected word.
        assert!(validate(&rules(&[], &["-(mini|nano)"], &[])).is_err());
        // -latest / -preview: preview is protected, latest is not.
        assert!(validate(&rules(&[], &["-latest"], &[])).is_ok());
        assert!(validate(&rules(&[], &["-preview"], &[])).is_err());
    }

    #[test]
    fn prefix_shape_is_enforced() {
        assert!(validate(&rules(&[""], &[], &[])).is_err());
        assert!(validate(&rules(&["vendor/x-"], &[], &[])).is_err());
        assert!(validate(&rules(&["noseparator"], &[], &[])).is_err());
        assert!(validate(&rules(&["dup-", "DUP-"], &[], &[])).is_err());
        assert!(validate(&rules(&["(unclosed"], &[], &[])).is_err());
        // Lookaround is JS-only; the Rust engine rejects it at save time.
        assert!(validate(&rules(&["(?=x)x-"], &[], &[])).is_err());
    }

    #[test]
    fn mapping_stability_and_conflicts_are_enforced() {
        // Canonical still carries a strippable suffix → unstable.
        assert!(validate(&rules(&[], &["-cc"], &[("a-cc", "b-cc")])).is_err());
        // Two variants folding to the same key with different canonicals.
        assert!(
            validate(&rules(
                &[],
                &["-cc"],
                &[
                    ("claude-opus-4-6", "claude-opus-4.6"),
                    ("claude.opus.4.6", "opus-4.6")
                ]
            ))
            .is_err()
        );
        // Same key, same canonical: not a conflict.
        validate(&rules(
            &[],
            &["-cc"],
            &[
                ("claude-opus-4-6-cc", "claude-opus-4.6"),
                ("claude-opus-4-6", "claude-opus-4.6"),
            ],
        ))
        .unwrap();
        assert!(validate(&rules(&[], &[], &[("x", "bad/name")])).is_err());
        assert!(validate(&rules(&[], &[], &[("", "x")])).is_err());
    }

    #[test]
    fn bracket_prefix_strips_without_the_hyphen() {
        // '[官B]-' also matches '[官B]claude…' — the mapping key must fold both.
        let normalizer = ModelNormalizer::new(&rules(&["\\[[^\\]]+\\]-?"], &[], &[]));
        assert_eq!(
            dot_dash_key(&strip_path_and_router_prefix(
                "[官B]claude-opus-4-6",
                &normalizer.prefixes
            )),
            dot_dash_key(&strip_path_and_router_prefix(
                "[官B]-claude-opus-4-6",
                &normalizer.prefixes
            )),
        );
    }

    #[test]
    fn settings_shape_is_checked() {
        let mut settings = HashMap::new();
        settings.insert(PREFIXES_KEY.to_string(), serde_json::json!(["ok-"]));
        settings.insert(SUFFIXES_KEY.to_string(), serde_json::json!("not-an-array"));
        assert!(rules_from_settings(&settings).is_err());
        settings.insert(SUFFIXES_KEY.to_string(), serde_json::json!(["-cc"]));
        settings.insert(
            MAPPINGS_KEY.to_string(),
            serde_json::json!([{"variant": "a", "canonical": "b"}]),
        );
        let rules = rules_from_settings(&settings).unwrap();
        assert_eq!(
            rules.explicit_mappings,
            vec![("a".to_string(), "b".to_string())]
        );
        settings.insert(
            MAPPINGS_KEY.to_string(),
            serde_json::json!([{"variant": 3}]),
        );
        assert!(rules_from_settings(&settings).is_err());
    }

    #[test]
    fn empty_lists_fall_back_to_builtins_for_mapping_checks() {
        // The advertised default mode: empty lists mean the builtin rules.
        // A canonical the builtin -latest suffix would rewrite is unstable.
        assert!(validate(&rules(&[], &[], &[("v", "gpt-4o-latest")])).is_err());
        // Two variants the builtin dmxapi- prefix folds onto one key conflict.
        assert!(validate(&rules(&[], &[], &[("dmxapi-a", "a"), ("a", "b")])).is_err());
        // A canonical stable under the builtins passes with empty lists.
        validate(&rules(&[], &[], &[("v-cc", "gpt-4o")])).unwrap();
    }

    #[test]
    fn colon_and_at_alternates_keep_their_leading_character() {
        // '-:free' also matches ':free' (frontend suffix.slice(1)), NOT 'free'.
        // Canonical 'modelfree' does not end in ':free', so the mapping is stable.
        validate(&rules(&[], &["-:free"], &[("x", "modelfree")])).unwrap();
        // The ':free' alternate really strips: canonical 'model:free' is unstable.
        assert!(validate(&rules(&[], &["-:free"], &[("x", "model:free")])).is_err());
        // '-@\\d+' also matches '@\\d+' — not bare digits.
        validate(&rules(&[], &["-@\\d+"], &[("x", "model123")])).unwrap();
        assert!(validate(&rules(&[], &["-@\\d+"], &[("x", "model@123")])).is_err());
    }
}
