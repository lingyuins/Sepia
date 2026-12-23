use sqlx::Row;
use std::collections::HashSet;

use crate::{ProviderProtocol, Store};

/// Store-level guard for route candidate weights: a supplied non-empty list
/// must cover every candidate. Management handlers also reject an explicit
/// empty list; direct store callers treat it as omitted (preserving rows).
pub(crate) fn validate_route_weights(
    candidates: usize,
    weights: Option<&[i64]>,
) -> Result<(), String> {
    if let Some(weights) = weights
        && !weights.is_empty()
        && weights.len() != candidates
    {
        return Err("weights must match candidates".into());
    }
    Ok(())
}
pub struct RouteUpdate<'a> {
    pub slug: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub patterns: &'a [String],
    pub is_default: bool,
    pub list_members: bool,
    pub enabled: bool,
    pub candidates: &'a [(i64, String)],
    /// `None` keeps the stored strategy.
    pub strategy: Option<&'a str>,
    /// Parallel to `candidates`; `None` keeps stored weights by candidate
    /// identity, missing entries default to weight 1.
    pub weights: Option<&'a [i64]>,
    /// Built-in outbound request rewriting (replaces the stored config).
    pub rewrite: &'a crate::rewrite::RewriteConfig,
}
pub struct ProviderUpdate<'a> {
    pub id: i64,
    pub name: &'a str,
    pub protocol: ProviderProtocol,
    pub endpoint: &'a str,
    pub models: &'a [String],
    pub group: &'a str,
    pub enabled: bool,
    pub plugin_id: Option<&'a str>,
    pub mode: &'a str,
    /// Outbound proxy pool binding; `None` connects directly.
    pub proxy_pool_id: Option<i64>,
    /// Built-in outbound request rewriting (replaces the stored config).
    pub rewrite: &'a crate::rewrite::RewriteConfig,
}
/// Partial provider edit for the MCP surface: only the fields an agent may
/// change are exposed, everything else (plugin binding, channel mode, enabled
/// state) is read back and preserved. `None` keeps the stored value; an
/// explicit empty `models` list is rejected, never a wipe.
#[derive(Debug, Default)]
pub struct ProviderPatch<'a> {
    pub name: Option<&'a str>,
    pub endpoint: Option<&'a str>,
    pub models: Option<&'a [String]>,
    pub group: Option<&'a str>,
    /// Upstream protocol; `None` keeps the stored one.
    pub protocol: Option<ProviderProtocol>,
    /// Outbound proxy pool binding, three-state: `None` keeps the stored
    /// binding, `Some(None)` connects directly, `Some(Some(id))` binds a pool
    /// that must exist.
    pub proxy_pool_id: Option<Option<i64>>,
    /// Built-in outbound request rewriting; `None` keeps the stored rules.
    pub rewrite: Option<&'a crate::rewrite::RewriteConfig>,
}

pub(crate) fn validate_provider_fields(
    name: &str,
    endpoint: &str,
    models: &[String],
    plugin_id: Option<&str>,
    mode: &str,
) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("provider name required".into());
    }
    if models.is_empty() {
        return Err("provider models required".into());
    }
    if mode != "single" && mode != "unified" {
        return Err("mode must be single or unified".into());
    }
    validate_provider_endpoint(endpoint, plugin_id)
}

pub(crate) fn validate_provider_endpoint(
    endpoint: &str,
    plugin_id: Option<&str>,
) -> Result<(), String> {
    let endpoint = endpoint.trim();
    if plugin_id.is_some() && endpoint.is_empty() {
        return Ok(());
    }
    let parsed = url::Url::parse(endpoint).map_err(|error| error.to_string())?;
    if plugin_id.is_some() && parsed.scheme() == "plugin" {
        if parsed.host_str().is_some_and(|host| !host.is_empty()) {
            return Ok(());
        }
        return Err("plugin provider endpoint must name a plugin".into());
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("provider endpoint must be HTTP(S)".into());
    }
    Ok(())
}

impl Store {
    pub async fn update_provider(&self, input: ProviderUpdate<'_>) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        Self::update_provider_tx(&mut tx, input).await?;
        tx.commit().await.map_err(|e| e.to_string())
    }

    pub(crate) async fn update_provider_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        input: ProviderUpdate<'_>,
    ) -> Result<(), String> {
        let ProviderUpdate {
            id,
            name,
            protocol,
            endpoint,
            models,
            group,
            enabled,
            plugin_id,
            mode,
            proxy_pool_id,
            rewrite,
        } = input;
        validate_provider_fields(name, endpoint, models, plugin_id, mode)?;
        sqlx::query(
            "UPDATE providers SET name = ?, protocol = ?, endpoint = ?, group_id = ?, enabled = ?, plugin_id = ?, mode = ?, headers = ?, param_replace = ?, prompt_replace = ?, param_defaults = ?, proxy_pool_id = ? WHERE id = ?",
        )
        .bind(name)
        .bind(protocol.as_str())
        .bind(endpoint)
        .bind(group)
        .bind(enabled)
        .bind(plugin_id)
        .bind(mode)
        .bind(serde_json::to_string(&rewrite.headers).map_err(|e| e.to_string())?)
        .bind(serde_json::to_string(&rewrite.param_replace).map_err(|e| e.to_string())?)
        .bind(serde_json::to_string(&rewrite.prompt_replace).map_err(|e| e.to_string())?)
        .bind(serde_json::to_string(&rewrite.param_defaults).map_err(|e| e.to_string())?)
        .bind(proxy_pool_id)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let mut added: Vec<String> = Vec::new();
        for model in models {
            let inserted = sqlx::query("INSERT INTO provider_models (provider_id, model) VALUES (?, ?) ON CONFLICT(provider_id, model) DO NOTHING").bind(id).bind(model).execute(&mut *tx).await.map_err(|e| e.to_string())?;
            if inserted.rows_affected() > 0 {
                added.push(model.clone());
            }
        }
        // Pruning is resolved against the stored rows in Rust instead of a
        // JSON table function, so the same statement works on every supported
        // dialect. Membership is exact string equality, which is what the
        // previous SQLite `NOT IN` comparison did.
        let keep: HashSet<&str> = models.iter().map(String::as_str).collect();
        let stored_models: Vec<String> =
            sqlx::query_scalar("SELECT model FROM provider_models WHERE provider_id = ?")
                .bind(id)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        for model in &stored_models {
            if keep.contains(model.as_str()) {
                continue;
            }
            sqlx::query("DELETE FROM provider_models WHERE provider_id = ? AND model = ?")
                .bind(id)
                .bind(model)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        // Only NEWLY added models backfill reference prices from the stored
        // catalog: an existing channel keeps every stored price, including
        // cache columns an operator explicitly cleared to 0.
        if !added.is_empty() {
            Self::backfill_new_models(tx, id, &added).await?;
        }
        // Models removed from the catalog can no longer be served: drop their
        // route candidates, then remove only the affected routes left without
        // any candidate. Pre-existing empty routes (update_route accepts an
        // empty candidate list) are unrelated to this save and stay untouched.
        let mut affected: Vec<i64> = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        let candidates =
            sqlx::query("SELECT route_id, model FROM route_candidates WHERE provider_id = ?")
                .bind(id)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        for row in candidates {
            let model: String = row.get("model");
            if keep.contains(model.as_str()) {
                continue;
            }
            let route_id: i64 = row.get("route_id");
            if !affected.contains(&route_id) {
                affected.push(route_id);
            }
            if !removed.contains(&model) {
                removed.push(model);
            }
        }
        // Deleting by (provider, model) instead of by the collected row ids
        // keeps one statement per removed model and prunes every visible row
        // still holding that model.
        for model in &removed {
            sqlx::query("DELETE FROM route_candidates WHERE provider_id = ? AND model = ?")
                .bind(id)
                .bind(model.as_str())
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        for route_id in affected {
            sqlx::query(
                "DELETE FROM routes WHERE id = ? AND NOT EXISTS (SELECT 1 FROM route_candidates WHERE route_id = ?)",
            )
            .bind(route_id)
            .bind(route_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    /// Applies a partial provider edit through the same full-row update the
    /// console uses, so model pruning and route-candidate cascades stay
    /// identical. Address edits reach `provider_endpoints` too — inference reads
    /// that row, not `providers.endpoint` — in the same transaction, so a
    /// rejected address reconciliation cannot leave a half-applied edit behind.
    /// Unified channels own several addresses with per-address keys, so their
    /// addresses stay console-only.
    pub async fn patch_provider(
        &self,
        id: i64,
        patch: ProviderPatch<'_>,
    ) -> Result<crate::Provider, String> {
        let existing = self.provider(id).await?;
        let mode = self.provider_mode(id).await?;
        if let Some(models) = patch.models
            && models.is_empty()
        {
            return Err("provider models must not be empty".into());
        }
        let endpoint = patch
            .endpoint
            .map(|value| value.trim_end_matches('/').to_string());
        let name = patch.name.unwrap_or(&existing.name);
        let models = patch.models.unwrap_or(&existing.models);
        let endpoint_value = endpoint.as_deref().unwrap_or(&existing.endpoint);
        let protocol = patch.protocol.unwrap_or(existing.protocol);
        let proxy_pool_id = patch.proxy_pool_id.unwrap_or(existing.proxy_pool_id);
        if let Some(pool_id) = proxy_pool_id
            && self.proxy_pool(pool_id).await?.is_none()
        {
            return Err("proxy pool not found".into());
        }
        let rewrite = patch.rewrite.unwrap_or(&existing.rewrite);
        validate_provider_fields(
            name,
            endpoint_value,
            models,
            existing.plugin_id.as_deref(),
            &mode,
        )?;
        if let Some(endpoint) = endpoint.as_deref() {
            if mode != "single" {
                return Err("unified channel addresses must be edited in the console".into());
            }
            let parsed = url::Url::parse(endpoint).map_err(|e| e.to_string())?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("provider endpoint must be HTTP(S)".into());
            }
        }
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        Self::update_provider_tx(
            &mut tx,
            ProviderUpdate {
                id,
                name,
                protocol,
                endpoint: endpoint.as_deref().unwrap_or(&existing.endpoint),
                models,
                group: patch.group.unwrap_or(&existing.group_id),
                enabled: existing.enabled,
                plugin_id: existing.plugin_id.as_deref(),
                mode: &mode,
                proxy_pool_id,
                rewrite,
            },
        )
        .await?;
        if let Some(endpoint) = endpoint.as_deref() {
            Self::sync_provider_endpoints_tx(&mut tx, id, &[(None, endpoint)]).await?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        self.provider(id).await
    }
    pub async fn update_route(&self, id: i64, input: RouteUpdate<'_>) -> Result<(), String> {
        self.update_route_with_max_attempts(id, input, None).await
    }

    /// Updates the route and, when supplied, its attempt-budget override in
    /// the same transaction as the candidates and strategy.
    pub async fn update_route_with_max_attempts(
        &self,
        id: i64,
        input: RouteUpdate<'_>,
        max_attempts: Option<Option<i64>>,
    ) -> Result<(), String> {
        let RouteUpdate {
            slug,
            name,
            description,
            patterns,
            is_default,
            list_members,
            enabled,
            candidates,
            strategy,
            weights,
            rewrite,
        } = input;
        if let Some(strategy) = strategy
            && crate::strategy::Strategy::parse(strategy).is_none()
        {
            return Err(format!("unknown route strategy: {strategy}"));
        }
        if max_attempts
            .is_some_and(|value| value.is_some_and(|attempts| !(0..=64).contains(&attempts)))
        {
            return Err(
                "route max_attempts must be an integer between 0 and 64 (0 = unlimited)".into(),
            );
        }
        validate_route_weights(candidates.len(), weights)?;
        let weights = weights.filter(|weights| !weights.is_empty());
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let (stored_strategy, stored_max_attempts): (String, Option<i64>) =
            sqlx::query_as("SELECT strategy, max_attempts FROM routes WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut tx)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("unknown route")?;
        let stored_weights: Vec<(i64, String, i64)> = if weights.is_none() {
            sqlx::query_as(
                "SELECT provider_id, model, weight FROM route_candidates WHERE route_id = ?",
            )
            .bind(id)
            .fetch_all(&mut tx)
            .await
            .map_err(|e| e.to_string())?
        } else {
            Vec::new()
        };
        let strategy = strategy.unwrap_or(&stored_strategy);
        let max_attempts = max_attempts.unwrap_or(stored_max_attempts);
        sqlx::query("UPDATE routes SET slug = ?, name = ?, description = ?, patterns = ?, is_default = ?, list_members = ?, enabled = ?, strategy = ?, max_attempts = ?, headers = ?, param_replace = ?, prompt_replace = ?, param_defaults = ? WHERE id = ?").bind(slug).bind(name).bind(description).bind(serde_json::to_string(patterns).map_err(|e| e.to_string())?).bind(is_default).bind(list_members).bind(enabled).bind(strategy).bind(max_attempts).bind(serde_json::to_string(&rewrite.headers).map_err(|e| e.to_string())?).bind(serde_json::to_string(&rewrite.param_replace).map_err(|e| e.to_string())?).bind(serde_json::to_string(&rewrite.prompt_replace).map_err(|e| e.to_string())?).bind(serde_json::to_string(&rewrite.param_defaults).map_err(|e| e.to_string())?).bind(id).execute(&mut tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM route_candidates WHERE route_id = ?")
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        for (position, (provider, model)) in candidates.iter().enumerate() {
            let weight = match weights {
                Some(weights) => weights.get(position).copied().unwrap_or(1),
                None => stored_weights
                    .iter()
                    .find(|(saved_provider, saved_model, _)| {
                        saved_provider == provider && saved_model == model
                    })
                    .map(|(_, _, weight)| *weight)
                    .unwrap_or(1),
            }
            .clamp(1, 100);
            sqlx::query("INSERT INTO route_candidates (route_id, provider_id, model, position, weight) VALUES (?, ?, ?, ?, ?)").bind(id).bind(provider).bind(model).bind(position as i64).bind(weight).execute(&mut tx).await.map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Deletes the whole request history (attempts and bodies cascade) under
    /// the SAME batched write-lock contract as `Store::prune_requests`: a
    /// single `DELETE FROM requests` over multi-GiB captured bodies holds the
    /// write lock past sqlx's 5 s busy_timeout and starves every concurrent
    /// `begin_request` (the 2026-12-06 production incident shape).
    pub async fn clear_requests(&self) -> Result<(), String> {
        loop {
            let affected =
                sqlx::query("DELETE FROM requests WHERE id IN (SELECT id FROM requests LIMIT 100)")
                    .execute(&self.pool)
                    .await
                    .map_err(|e| e.to_string())?
                    .rows_affected();
            if affected < 100 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Vec<String> {
        vec!["model".into()]
    }

    #[test]
    fn provider_validation_is_shared_by_create_and_update_paths() {
        assert!(
            validate_provider_fields("name", "https://example.test", &models(), None, "single")
                .is_ok()
        );
        assert!(
            validate_provider_fields(" ", "https://example.test", &models(), None, "single")
                .is_err()
        );
        assert!(
            validate_provider_fields("name", "https://example.test", &[], None, "single").is_err()
        );
        assert!(
            validate_provider_fields("name", "file:///tmp/provider", &models(), None, "single")
                .is_err()
        );
        assert!(validate_provider_fields("name", "", &models(), Some("plugin"), "single").is_ok());
    }

    #[test]
    fn provider_endpoint_validation_rejects_invalid_unified_addresses() {
        assert!(validate_provider_endpoint("https://one.example", None).is_ok());
        assert!(validate_provider_endpoint("plugin://provider", None).is_err());
    }
}
