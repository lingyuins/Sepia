use crate::Store;
use chrono::Utc;
use sqlx::Row;
use uuid::Uuid;
/// The "configured price" gate shared by billing and analytics coverage:
/// a channel counts as priced only when BOTH prices are > 0 (a cache-only
/// sync row must never look priced).
pub(crate) const PRICED_GATE: &str = "input_price_micros > 0 AND output_price_micros > 0";
/// Old rows have no coverage snapshot. Only a positive recorded charge proves
/// pricing for them. Never let edits to the catalog change historical counts.
pub(crate) const PRICED_EXISTS: &str = "r.status = 'success' AND COALESCE(r.priced, CASE WHEN r.cost_micros > 0 THEN 1 ELSE 0 END) = 1";

/// Whether a quota reservation failed because the client hit a quota or
/// pricing limit, rather than because the quota store itself failed.
///
/// Reservation errors are plain strings, and database errors often mention
/// quota tables or columns (for example `no such table: quota_usage`), so the
/// decision matches the known denial messages exactly instead of searching
/// for substrings.
pub(crate) fn is_quota_denial(message: &str) -> bool {
    matches!(
        message,
        "quota exceeded"
            | "amount quota exceeded"
            | "model quota exceeded"
            | "amount quota requires model pricing"
    )
}

#[derive(Debug)]
pub(crate) enum BindError {
    Denied(&'static str),
    Internal(String),
}

impl From<String> for BindError {
    fn from(message: String) -> Self {
        Self::Internal(message)
    }
}

impl BindError {
    fn into_message(self) -> String {
        match self {
            Self::Denied(message) => message.into(),
            Self::Internal(message) => message,
        }
    }
}

pub(crate) enum Binding {
    Estimated,
    UnboundedRealtime,
}

// Return the matching policy from this same transaction so an unbounded
// session cannot slip through on the strength of an earlier policy read.
async fn check_model_quota(
    connection: &mut crate::database::DatabaseTransaction<'_>,
    key_id: i64,
    model: &str,
    period: &str,
    tokens: i64,
    own_tokens: Option<i64>,
) -> Result<Option<crate::policy::ModelQuota>, BindError> {
    let policy = sqlx::query_scalar::<_, String>(
        "SELECT model_quotas FROM client_key_policies WHERE client_key_id = ?",
    )
    .bind(key_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|e| e.to_string())?;
    let quotas: std::collections::HashMap<String, crate::policy::ModelQuota> = policy
        .map(|value| serde_json::from_str(&value).map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or_default();
    let usage: Option<(i64, i64)> = sqlx::query_as(
        "SELECT requests, tokens FROM quota_model_usage WHERE client_key_id = ? AND model = ? AND period = ?",
    )
    .bind(key_id)
    .bind(model)
    .bind(period)
    .fetch_optional(connection)
    .await
    .map_err(|e| e.to_string())?;
    let (requests, used) = usage.unwrap_or_default();
    let requests = requests - i64::from(own_tokens.is_some());
    let used = used - own_tokens.unwrap_or(0);
    let quota = quotas.get(model).copied();
    if requests.checked_add(1).is_none()
        || used.checked_add(tokens).is_none()
        || quota.is_some_and(|quota| {
            quota.rpm > 0 && requests >= quota.rpm
                || quota.tpm > 0 && used as i128 + tokens as i128 > quota.tpm as i128
        })
    {
        return Err(BindError::Denied("model quota exceeded"));
    }
    Ok(quota)
}

/// Billing terms captured atomically when an upstream attempt is admitted.
/// Missing pricing stays distinct from a configured price rounded to zero.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModelPricing {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    configured: bool,
}

impl ModelPricing {
    /// Cost in micros. Inclusive input counts contain both cache categories;
    /// unset cache prices fall back to the ordinary input price.
    pub fn cost(
        self,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        cache_write_tokens: u64,
        cached_included: bool,
    ) -> i64 {
        let input_price = self.input as i128;
        let cache_price = if self.cache_read > 0 {
            self.cache_read as i128
        } else {
            input_price
        };
        let write_price = if self.cache_write > 0 {
            self.cache_write as i128
        } else {
            input_price
        };
        let cached = cached_tokens as i128;
        let cache_write = cache_write_tokens as i128;
        let uncached = if cached_included {
            (input_tokens as i128 - cached - cache_write).max(0)
        } else {
            input_tokens as i128
        };
        let micros = uncached * input_price
            + cached * cache_price
            + cache_write * write_price
            + output_tokens as i128 * self.output as i128;
        if micros <= 0 {
            return 0;
        }
        i64::try_from(micros / 1_000_000).unwrap_or(i64::MAX)
    }

    /// All live protocols normalize cache reads and writes into input tokens.
    pub(crate) fn charge(self, input: u64, output: u64, cached: u64, written: u64) -> Option<i64> {
        self.configured
            .then(|| self.cost(input, output, cached, written, true))
    }

    fn estimate(self, input_tokens: i64, output_tokens: i64) -> Result<i64, String> {
        if !self.configured {
            return Err("amount quota requires model pricing".into());
        }
        let numerator =
            self.input as i128 * input_tokens as i128 + self.output as i128 * output_tokens as i128;
        i64::try_from((numerator + 999_999) / 1_000_000)
            .map_err(|_| "invalid amount reservation".into())
    }
}

async fn model_pricing(
    connection: &mut crate::database::DatabaseTransaction<'_>,
    provider_id: Option<i64>,
    model: &str,
) -> Result<ModelPricing, String> {
    // Only standalone estimates can lack a provider. A routed attempt must
    // never borrow another provider's quote, even for an unpriced model.
    let selector = if provider_id.is_some() {
        "AND provider_id = ?"
    } else {
        "ORDER BY (CAST(input_price_micros AS REAL) + output_price_micros) DESC, provider_id LIMIT 1"
    };
    let sql = format!(
        "SELECT input_price_micros, output_price_micros, cache_read_price_micros, cache_write_price_micros FROM provider_models WHERE model = ? AND {PRICED_GATE} {selector}"
    );
    let mut query = sqlx::query(&sql).bind(model);
    if let Some(id) = provider_id {
        query = query.bind(id);
    }
    let row = query
        .fetch_optional(connection)
        .await
        .map_err(|e| e.to_string())?;
    Ok(row
        .map(|row| ModelPricing {
            input: row.get("input_price_micros"),
            output: row.get("output_price_micros"),
            cache_read: row.get("cache_read_price_micros"),
            cache_write: row.get("cache_write_price_micros"),
            configured: true,
        })
        .unwrap_or_default())
}

async fn estimate_model_cost(
    connection: &mut crate::database::DatabaseTransaction<'_>,
    model: &str,
    input_tokens: i64,
    output_tokens: i64,
) -> Result<i64, String> {
    model_pricing(connection, None, model)
        .await?
        .estimate(input_tokens, output_tokens)
}

impl Store {
    /// Only called during startup, before this process accepts requests. All
    /// durable reservations then belong to guards lost with the old process,
    /// including a reservation committed before its guard was constructed.
    pub(crate) async fn recover_orphaned_quota(&self) -> Result<(), String> {
        loop {
            let ids: Vec<String> =
                sqlx::query_scalar("SELECT id FROM quota_reservations LIMIT 100")
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|e| e.to_string())?;
            for id in &ids {
                self.settle_quota_amount(id, 0, 0).await?;
            }
            if ids.len() < 100 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// Retention for the quota detail rows (#369). A quota `period` is either
    /// a UTC minute (`YYYYMMDDHHMM`) or its UTC day (`YYYYMMDD`); both compare
    /// correctly as strings against a cutoff of the same shape.
    ///
    /// `quota_model_usage` only answers for the current minute, so rows older
    /// than the cutoff can go. `quota_usage` also carries the all-time token
    /// counter a `token_limit` is enforced against, so a finished minute row
    /// is folded into its day row (requests/tokens added — `amount_micros`
    /// lives only on day rows, the reservation settle writes there) and the
    /// day row itself is never removed: the row count stops growing while the
    /// enforced total stays exact. The fold reads the minute rows into Rust
    /// and writes with bound values, so no engine meets a same-table
    /// subquery UPDATE; batches and the inter-batch pause match the other
    /// retention sweeps.
    pub(crate) async fn prune_quota_usage(&self, days: u64) -> Result<u64, String> {
        // 0 keeps the details forever, like the request-body retention.
        if days == 0 {
            return Ok(0);
        }
        let cutoff_minute = (Utc::now() - chrono::Duration::days(days as i64))
            .format("%Y%m%d%H%M")
            .to_string();
        let mut deleted = 0u64;
        loop {
            // One batch: up to 100 finished minutes, folded and removed
            // inside a single immediate transaction so a concurrent reserve
            // never sees a minute half-folded. A minute still referenced by
            // an open reservation is skipped: the settlement writes its
            // token delta to the original minute rows, so folding them away
            // would silently lose that delta when the request finishes
            // (#617 review). Open reservations are bounded by the request
            // lifetime, so the sweep still converges.
            let minutes: Vec<(i64, String, i64, i64)> = sqlx::query_as(
                "SELECT client_key_id, period, requests, tokens FROM quota_usage
                 WHERE LENGTH(period) = 12 AND period < ?
                   AND NOT EXISTS (
                       SELECT 1 FROM quota_reservations r
                       WHERE r.client_key_id = quota_usage.client_key_id
                         AND SUBSTR(REPLACE(REPLACE(REPLACE(REPLACE(r.created_at, '-', ''), ':', ''), 'T', ''), '+', ''), 1, 12) = quota_usage.period
                   )
                 LIMIT 100",
            )
            .bind(&cutoff_minute)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            let mut tx = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|e| e.to_string())?;
            let mut folded = 0u64;
            for (key_id, period, requests, tokens) in &minutes {
                let day = period[..8].to_string();
                sqlx::query(
                    "INSERT INTO quota_usage (client_key_id, period) VALUES (?, ?) ON CONFLICT DO NOTHING",
                )
                .bind(key_id)
                .bind(&day)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
                sqlx::query(
                    "UPDATE quota_usage SET requests = requests + ?, tokens = tokens + ? WHERE client_key_id = ? AND period = ?",
                )
                .bind(requests)
                .bind(tokens)
                .bind(key_id)
                .bind(&day)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
                sqlx::query("DELETE FROM quota_usage WHERE client_key_id = ? AND period = ?")
                    .bind(key_id)
                    .bind(period)
                    .execute(&mut tx)
                    .await
                    .map_err(|e| e.to_string())?;
                folded += 1;
            }
            // Bounded like the fold: one pass of model rows per batch, so a
            // multi-year table is released gradually. The same open-
            // reservation protection as the fold: settlement writes the
            // model-minute delta to the original row (#617 review).
            let model_rows: Vec<(i64, String, String)> = sqlx::query_as(
                "SELECT client_key_id, model, period FROM quota_model_usage
                 WHERE period < ?
                   AND NOT EXISTS (
                       SELECT 1 FROM quota_reservations r
                       WHERE r.client_key_id = quota_model_usage.client_key_id
                         AND r.model = quota_model_usage.model
                         AND SUBSTR(REPLACE(REPLACE(REPLACE(REPLACE(r.created_at, '-', ''), ':', ''), 'T', ''), '+', ''), 1, 12) = quota_model_usage.period
                   )
                 LIMIT 100",
            )
            .bind(&cutoff_minute)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            let placeholders = vec!["(?, ?, ?)"; model_rows.len()].join(", ");
            let sql = format!(
                "DELETE FROM quota_model_usage WHERE (client_key_id, model, period) IN ({placeholders})"
            );
            let mut delete = sqlx::query(&sql);
            for (key_id, model, period) in &model_rows {
                delete = delete.bind(key_id).bind(model).bind(period);
            }
            let models = if model_rows.is_empty() {
                0
            } else {
                delete
                    .execute(&mut tx)
                    .await
                    .map_err(|e| e.to_string())?
                    .rows_affected()
            };
            tx.commit().await.map_err(|e| e.to_string())?;
            deleted += folded + models;
            if folded + models < 100 {
                return Ok(deleted);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    pub async fn authorize_model(&self, key_id: i64, model: &str) -> Result<bool, String> {
        let models: String =
            sqlx::query("SELECT models FROM client_keys WHERE id = ? AND enabled = 1")
                .bind(key_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("unknown client key")?
                .get("models");
        let models: Vec<String> = serde_json::from_str(&models).map_err(|e| e.to_string())?;
        Ok(models
            .iter()
            .any(|pattern| crate::server::glob(pattern, model)))
    }
    pub async fn reserve_quota(
        &self,
        key_id: i64,
        model: &str,
        tokens: i64,
    ) -> Result<String, String> {
        // Legacy callers supply a total; split it evenly to retain the
        // historical blended-price estimate. Request handlers know both parts.
        self.reserve_quota_estimate(key_id, model, tokens / 2, tokens - tokens / 2)
            .await
    }

    pub async fn reserve_quota_estimate(
        &self,
        key_id: i64,
        model: &str,
        input_tokens: i64,
        output_tokens: i64,
    ) -> Result<String, String> {
        self.reserve_quota_at(
            key_id,
            Some(model),
            input_tokens,
            output_tokens,
            Utc::now(),
            Uuid::new_v4().to_string(),
        )
        .await
    }

    /// Reserve key-wide limits once. A route has no billing model until an
    /// actual candidate is ready to send; binding below checks that model.
    pub(crate) async fn reserve_route_quota(
        &self,
        id: String,
        key_id: i64,
        input_tokens: i64,
        output_tokens: i64,
    ) -> Result<String, String> {
        self.reserve_quota_at(key_id, None, input_tokens, output_tokens, Utc::now(), id)
            .await
    }

    async fn reserve_quota_at(
        &self,
        key_id: i64,
        model: Option<&str>,
        input_tokens: i64,
        output_tokens: i64,
        now: chrono::DateTime<Utc>,
        id: String,
    ) -> Result<String, String> {
        if input_tokens < 0 || output_tokens < 0 {
            return Err("invalid token reservation".into());
        }
        let tokens = input_tokens
            .checked_add(output_tokens)
            .ok_or("invalid token reservation")?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let row = sqlx::query("SELECT token_limit, max_amount_micros, rpm, tpm FROM client_keys WHERE id = ? AND enabled = 1").bind(key_id).fetch_one(&mut tx).await.map_err(|e| e.to_string())?;
        let period = now.format("%Y%m%d%H%M").to_string();
        sqlx::query(
            "INSERT INTO quota_usage (client_key_id, period) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(key_id)
        .bind(&period)
        .execute(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        let usage = sqlx::query(
            "SELECT requests, tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key_id)
        .bind(&period)
        .fetch_one(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        let requests: i64 = usage.get("requests");
        let minute_tokens: i64 = usage.get("tokens");
        let rpm: i64 = row.get("rpm");
        let tpm: i64 = row.get("tpm");
        let used: i64 =
            sqlx::query("SELECT COALESCE(SUM(tokens), 0) FROM quota_usage WHERE client_key_id = ?")
                .bind(key_id)
                .fetch_one(&mut tx)
                .await
                .map_err(|e| e.to_string())?
                .get(0);
        if requests.checked_add(1).is_none()
            || rpm > 0 && requests >= rpm
            || minute_tokens.checked_add(tokens).is_none()
            || tpm > 0 && minute_tokens as i128 + tokens as i128 > tpm as i128
            || used.checked_add(tokens).is_none()
            || row.get::<i64, _>("token_limit") > 0
                && used as i128 + tokens as i128 > row.get::<i64, _>("token_limit") as i128
        {
            return Err("quota exceeded".into());
        }
        if let Some(model) = model {
            check_model_quota(&mut tx, key_id, model, &period, tokens, None)
                .await
                .map_err(BindError::into_message)?;
        }
        let day = now.format("%Y%m%d").to_string();
        sqlx::query(
            "INSERT INTO quota_usage (client_key_id, period) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(key_id)
        .bind(&day)
        .execute(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        let mut reserved_cost = 0;
        if let Some(model) = model.filter(|_| row.get::<i64, _>("max_amount_micros") > 0) {
            let spent: i64 = sqlx::query("SELECT COALESCE(SUM(amount_micros), 0) FROM quota_usage WHERE client_key_id = ? AND period = ?").bind(key_id).bind(&day).fetch_one(&mut tx).await.map_err(|e| e.to_string())?.get(0);
            reserved_cost =
                estimate_model_cost(&mut tx, model, input_tokens, output_tokens).await?;
            if spent as i128 + reserved_cost as i128
                > row.get::<i64, _>("max_amount_micros") as i128
            {
                return Err("amount quota exceeded".into());
            }
        }
        sqlx::query("UPDATE quota_usage SET requests = requests + 1, tokens = tokens + ? WHERE client_key_id = ? AND period = ?").bind(tokens).bind(key_id).bind(&period).execute(&mut tx).await.map_err(|e| e.to_string())?;
        if let Some(model) = model {
            sqlx::query("INSERT INTO quota_model_usage (client_key_id, model, period, requests, tokens) VALUES (?, ?, ?, 1, ?) ON CONFLICT(client_key_id, model, period) DO UPDATE SET requests = requests + 1, tokens = tokens + excluded.tokens")
                .bind(key_id)
                .bind(model)
                .bind(&period)
                .bind(tokens)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        sqlx::query("UPDATE quota_usage SET amount_micros = amount_micros + ? WHERE client_key_id = ? AND period = ?").bind(reserved_cost).bind(key_id).bind(&day).execute(&mut tx).await.map_err(|e| e.to_string())?;
        sqlx::query("INSERT INTO quota_reservations (id, client_key_id, model, token_estimate, amount_micros, created_at, input_estimate, output_estimate, model_bound) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)").bind(&id).bind(key_id).bind(model.unwrap_or("")).bind(tokens).bind(reserved_cost).bind(now.to_rfc3339()).bind(input_tokens).bind(output_tokens).bind(model.is_some()).execute(&mut tx).await.map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// Move the outstanding model bucket atomically, leaving key-wide RPM
    /// and tokens untouched. A rejected candidate changes no reservation.
    pub async fn reassign_quota_model(
        &self,
        reservation: &str,
        provider_id: i64,
        model: &str,
    ) -> Result<ModelPricing, String> {
        self.bind_quota_model(reservation, provider_id, model, Binding::Estimated)
            .await
            .map_err(BindError::into_message)
    }

    pub(crate) async fn bind_quota_model(
        &self,
        reservation: &str,
        provider_id: i64,
        model: &str,
        binding: Binding,
    ) -> Result<ModelPricing, BindError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let row = sqlx::query("SELECT r.client_key_id, r.model, r.model_bound, r.token_estimate, r.input_estimate, r.output_estimate, r.amount_micros, r.created_at, k.max_amount_micros FROM quota_reservations r JOIN client_keys k ON k.id = r.client_key_id WHERE r.id = ? AND k.enabled = 1")
            .bind(reservation).fetch_one(&mut tx).await.map_err(|e| e.to_string())?;
        let key_id: i64 = row.get("client_key_id");
        let old_model: String = row.get("model");
        let bound: bool = row.get("model_bound");
        let same_model = bound && old_model == model;
        let tokens: i64 = row.get("token_estimate");
        let created = chrono::DateTime::parse_from_rfc3339(&row.get::<String, _>("created_at"))
            .map_err(|e| e.to_string())?;
        let period = created.format("%Y%m%d%H%M").to_string();
        let quota = check_model_quota(
            &mut tx,
            key_id,
            model,
            &period,
            tokens,
            same_model.then_some(tokens),
        )
        .await?;
        let day = created.format("%Y%m%d").to_string();
        let old_cost: i64 = row.get("amount_micros");
        let mut cost = 0;
        let limit: i64 = row.get("max_amount_micros");
        // A generic socket has no enforceable upper bound on future usage.
        // Its initial placeholder is only for key-wide admission.
        if matches!(binding, Binding::UnboundedRealtime)
            && (limit > 0 || quota.is_some_and(|q| q.tpm > 0))
        {
            return Err(BindError::Denied(
                "realtime usage cannot be bounded by quota",
            ));
        }
        let pricing = model_pricing(&mut tx, Some(provider_id), model).await?;
        if limit > 0 {
            cost = pricing.estimate(row.get("input_estimate"), row.get("output_estimate"))?;
            let spent: i64 = sqlx::query_scalar(
                "SELECT amount_micros FROM quota_usage WHERE client_key_id = ? AND period = ?",
            )
            .bind(key_id)
            .bind(&day)
            .fetch_one(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
            if spent as i128 - old_cost as i128 + cost as i128 > limit as i128 {
                return Err(BindError::Denied("amount quota exceeded"));
            }
        }
        if !same_model {
            if bound {
                sqlx::query("UPDATE quota_model_usage SET requests = requests - 1, tokens = tokens - ? WHERE client_key_id = ? AND model = ? AND period = ?")
                    .bind(tokens).bind(key_id).bind(&old_model).bind(&period).execute(&mut tx).await.map_err(|e| e.to_string())?;
            }
            sqlx::query("INSERT INTO quota_model_usage (client_key_id, model, period, requests, tokens) VALUES (?, ?, ?, 1, ?) ON CONFLICT(client_key_id, model, period) DO UPDATE SET requests = requests + 1, tokens = tokens + excluded.tokens")
                .bind(key_id).bind(model).bind(&period).bind(tokens).execute(&mut tx).await.map_err(|e| e.to_string())?;
        }
        sqlx::query("UPDATE quota_usage SET amount_micros = amount_micros + ? WHERE client_key_id = ? AND period = ?")
            .bind(cost - old_cost).bind(key_id).bind(&day).execute(&mut tx).await.map_err(|e| e.to_string())?;
        sqlx::query("UPDATE quota_reservations SET model = ?, model_bound = 1, amount_micros = ? WHERE id = ?")
            .bind(model).bind(cost).bind(reservation).execute(&mut tx).await.map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(pricing)
    }
    async fn settle_quota_inner(
        &self,
        reservation: &str,
        actual_tokens: i64,
        actual_cost_override: Option<i64>,
    ) -> Result<bool, String> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let settled =
            Self::settle_quota_tx(&mut tx, reservation, actual_tokens, actual_cost_override)
                .await?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(settled)
    }

    pub(crate) async fn settle_quota_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        reservation: &str,
        actual_tokens: i64,
        actual_cost_override: Option<i64>,
    ) -> Result<bool, String> {
        if actual_tokens < 0 {
            return Err("invalid actual usage".into());
        }
        if actual_cost_override.is_some_and(|cost| cost < 0) {
            return Err("invalid actual cost".into());
        }
        // A missing reservation returns Ok(false): hard-deleting a client
        // key clears its open reservations, and the guard verifies the key
        // is actually gone before accepting an unquota'd settlement.
        let Some(row) = sqlx::query(
            "SELECT client_key_id, model, token_estimate, amount_micros, created_at FROM quota_reservations WHERE id = ?",
        )
        .bind(reservation)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?
        else {
            return Ok(false);
        };
        let key_id: i64 = row.get("client_key_id");
        let reserved: i64 = row.get("token_estimate");
        let period = chrono::DateTime::parse_from_rfc3339(&row.get::<String, _>("created_at"))
            .map_err(|e| e.to_string())?
            .format("%Y%m%d%H%M")
            .to_string();
        sqlx::query("UPDATE quota_usage SET tokens = MAX(0, tokens + ?) WHERE client_key_id = ? AND period = ?").bind(actual_tokens - reserved).bind(key_id).bind(&period).execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("UPDATE quota_model_usage SET tokens = MAX(0, tokens + ?) WHERE client_key_id = ? AND model = ? AND period = ?")
            .bind(actual_tokens - reserved)
            .bind(key_id)
            .bind(row.get::<String, _>("model"))
            .bind(&period)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let reserved_cost: i64 = row.get("amount_micros");
        let reserved_tokens: i64 = row.get("token_estimate");
        let day = chrono::DateTime::parse_from_rfc3339(&row.get::<String, _>("created_at"))
            .map_err(|e| e.to_string())?
            .format("%Y%m%d")
            .to_string();
        let actual_cost = actual_cost_override.unwrap_or(if reserved_cost > 0 {
            i64::try_from(
                (reserved_cost as i128 * actual_tokens as i128) / reserved_tokens.max(1) as i128,
            )
            .unwrap_or(i64::MAX)
        } else {
            0
        });
        sqlx::query("UPDATE quota_usage SET amount_micros = MAX(0, amount_micros + ?) WHERE client_key_id = ? AND period = ?").bind(actual_cost - reserved_cost).bind(key_id).bind(day).execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM quota_reservations WHERE id = ?")
            .bind(reservation)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        Ok(true)
    }
    pub async fn settle_quota(
        &self,
        reservation: &str,
        actual_tokens: i64,
    ) -> Result<bool, String> {
        self.settle_quota_inner(reservation, actual_tokens, None)
            .await
    }
    pub async fn settle_quota_amount(
        &self,
        reservation: &str,
        actual_tokens: i64,
        actual_cost: i64,
    ) -> Result<bool, String> {
        self.settle_quota_inner(reservation, actual_tokens, Some(actual_cost))
            .await
    }
    pub async fn model_pricing(&self, model: &str) -> Result<ModelPricing, String> {
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let pricing = model_pricing(&mut transaction, None, model).await?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(pricing)
    }

    /// Cost in micros for one request. `cached_tokens` bills at the
    /// cache-read price when configured (>0), else at the normal input
    /// price; `cache_write_tokens` (Anthropic cache creation) bills at the
    /// cache-write price when configured, else at the input price.
    /// `cached_included` says whether `input_tokens` already counts the
    /// cached and cache-write tokens. The shared model normalizes EVERY
    /// protocol to the inclusive convention (the Anthropic decoder adds the
    /// parts in), so all production call sites pass `true`; `false` remains
    /// for callers holding a raw exclusive input count.
    pub async fn model_cost(
        &self,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        cache_write_tokens: u64,
        cached_included: bool,
    ) -> Result<i64, String> {
        Ok(self.model_pricing(model).await?.cost(
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
            cached_included,
        ))
    }
    pub async fn set_model_price(
        &self,
        provider_id: i64,
        model: &str,
        input_price_micros: i64,
        output_price_micros: i64,
        cache_read_price_micros: i64,
        cache_write_price_micros: i64,
    ) -> Result<(), String> {
        if input_price_micros <= 0 || output_price_micros <= 0 {
            return Err("model pricing required".into());
        }
        if cache_read_price_micros < 0 {
            return Err("cache read price cannot be negative".into());
        }
        if cache_write_price_micros < 0 {
            return Err("cache write price cannot be negative".into());
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let result = sqlx::query("UPDATE provider_models SET input_price_micros = ?, output_price_micros = ?, cache_read_price_micros = ?, cache_write_price_micros = ? WHERE provider_id = ? AND model = ?")
            .bind(input_price_micros).bind(output_price_micros).bind(cache_read_price_micros).bind(cache_write_price_micros).bind(provider_id).bind(model).execute(&mut tx).await.map_err(|e| e.to_string())?;
        // An unchanged MySQL update may also report zero affected rows.
        if result.rows_affected() == 0
            && sqlx::query("SELECT 1 FROM provider_models WHERE provider_id = ? AND model = ?")
                .bind(provider_id)
                .bind(model)
                .fetch_optional(&mut tx)
                .await
                .map_err(|e| e.to_string())?
                .is_none()
        {
            return Err("provider model not found".into());
        }
        tx.commit().await.map_err(|e| e.to_string())
    }
    pub async fn amount_used(&self, key_id: i64) -> Result<i64, String> {
        Ok(sqlx::query("SELECT COALESCE(SUM(amount_micros), 0) FROM quota_usage WHERE client_key_id = ? AND period = ?").bind(key_id).bind(Utc::now().format("%Y%m%d").to_string()).fetch_one(&self.pool).await.map_err(|e| e.to_string())?.get(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn admitted_pricing_follows_channel_reassignment_and_survives_catalog_deletion() {
        for budget in [0, 100] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::connect(&directory.path().join("pricing.db"))
                .await
                .unwrap();
            let mut channels = Vec::new();
            for (name, input, output, read, write) in [
                ("lower", 4_000_000, 1_000_000, 4_000_000, 4_000_000),
                ("highest", 2_000_000, 5_000_000, 500_000, 3_000_000),
                ("partial", 100_000_000, 0, 100_000_000, 100_000_000),
            ] {
                let provider = store
                    .create_provider(
                        crate::NewProvider {
                            name: name.into(),
                            protocol: crate::ProviderProtocol::OpenAI,
                            endpoint: "http://localhost/v1".into(),
                            models: vec!["m".into()],
                            plugin_id: None,
                            mode: "single".into(),
                            rewrite: Default::default(),
                        },
                        "secret",
                        &[],
                        &crate::KeyStore::testing(),
                    )
                    .await
                    .unwrap();
                sqlx::query("UPDATE provider_models SET input_price_micros = ?, output_price_micros = ?, cache_read_price_micros = ?, cache_write_price_micros = ? WHERE provider_id = ?")
                    .bind(input).bind(output).bind(read).bind(write).bind(provider.id).execute(&store.pool).await.unwrap();
                channels.push(provider.id);
            }
            let key = store
                .create_client_key(crate::UpsertClientKey {
                    name: "budget".into(),
                    models: vec!["*".into()],
                    token_limit: 0,
                    max_amount_micros: budget,
                    rpm: 0,
                    tpm: 0,
                    expires_at: None,
                    secret: None,
                })
                .await
                .unwrap();
            let reservation = store
                .reserve_route_quota(uuid::Uuid::new_v4().to_string(), key.id, 1, 1)
                .await
                .unwrap();
            let low = store
                .reassign_quota_model(&reservation, channels[0], "m")
                .await
                .unwrap();
            assert_eq!(low.charge(10, 4, 2, 1), Some(44));
            assert_eq!(
                store.amount_used(key.id).await.unwrap(),
                if budget > 0 { 5 } else { 0 }
            );
            let partial = store
                .reassign_quota_model(&reservation, channels[2], "m")
                .await;
            if budget > 0 {
                assert_eq!(partial.unwrap_err(), "amount quota requires model pricing");
                assert_eq!(store.amount_used(key.id).await.unwrap(), 5);
            } else {
                assert_eq!(partial.unwrap().charge(10, 4, 2, 1), None);
            }
            let pricing = store
                .reassign_quota_model(&reservation, channels[1], "m")
                .await
                .unwrap();
            assert_eq!(
                store.amount_used(key.id).await.unwrap(),
                if budget > 0 { 7 } else { 0 }
            );
            sqlx::query("DELETE FROM provider_models")
                .execute(&store.pool)
                .await
                .unwrap();
            assert_eq!(store.model_cost("m", 10, 4, 2, 1, true).await.unwrap(), 0);
            assert_eq!(pricing.cost(10, 4, 2, 1, true), 38);
            store
                .settle_quota_amount(&reservation, 14, pricing.cost(10, 4, 2, 1, true))
                .await
                .unwrap();
            assert_eq!(store.amount_used(key.id).await.unwrap(), 38);
        }
    }

    #[test]
    fn pricing_snapshot_preserves_cache_conventions_fallbacks_and_rounding() {
        let pricing = ModelPricing {
            input: 1_000_000,
            output: 2_000_000,
            cache_read: 100_000,
            cache_write: 1_500_000,
            configured: true,
        };
        assert_eq!(pricing.cost(14, 5, 8, 4, true), 18);
        assert_eq!(pricing.cost(2, 5, 8, 4, false), 18);
        let fallback = ModelPricing {
            cache_read: 0,
            cache_write: 0,
            ..pricing
        };
        assert_eq!(fallback.cost(14, 5, 8, 4, true), 24);
        let tiny = ModelPricing {
            input: 1,
            output: 1,
            ..pricing
        };
        assert_eq!(tiny.cost(1, 0, 0, 0, true), 0);
        assert_eq!(tiny.charge(1, 0, 0, 0), Some(0));
        assert_eq!(tiny.estimate(1, 0).unwrap(), 1);
        assert_eq!(ModelPricing::default().cost(14, 5, 8, 4, true), 0);
        assert_eq!(
            ModelPricing::default().estimate(0, 0).unwrap_err(),
            "amount quota requires model pricing"
        );
    }

    #[tokio::test]
    async fn reservation_uses_one_instant_for_minute_day_and_settlement() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("boundary.db"))
            .await
            .unwrap();
        let provider = store
            .create_provider(
                crate::NewProvider {
                    name: "priced".into(),
                    protocol: crate::ProviderProtocol::OpenAI,
                    endpoint: "http://localhost/v1".into(),
                    models: vec!["m".into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                "secret",
                &[],
                &crate::KeyStore::testing(),
            )
            .await
            .unwrap();
        store
            .set_model_price(provider.id, "m", 1_000_000, 1_000_000, 0, 0)
            .await
            .unwrap();
        let key = store
            .create_client_key(crate::UpsertClientKey {
                name: "boundary".into(),
                models: vec!["*".into()],
                token_limit: 10,
                max_amount_micros: 10,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap();
        let now = "2026-01-01T23:59:59.999999+00:00".parse().unwrap();
        let reservation = store
            .reserve_quota_at(
                key.id,
                Some("m"),
                5,
                5,
                now,
                uuid::Uuid::new_v4().to_string(),
            )
            .await
            .unwrap();
        store.settle_quota_amount(&reservation, 4, 4).await.unwrap();
        let rows: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT period, tokens, amount_micros FROM quota_usage WHERE client_key_id = ? ORDER BY period",
        )
        .bind(key.id)
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![("20260101".into(), 0, 4), ("202601012359".into(), 4, 0)]
        );
        let model_tokens: i64 = sqlx::query_scalar("SELECT tokens FROM quota_model_usage WHERE client_key_id = ? AND model = 'm' AND period = '202601012359'")
            .bind(key.id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(model_tokens, 4);
    }

    #[tokio::test]
    async fn quota_retention_folds_old_minutes_into_days_and_keeps_totals() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("quota-retention.db"))
            .await
            .unwrap();
        let key = store
            .create_client_key(crate::UpsertClientKey {
                name: "sweep".into(),
                models: vec!["*".into()],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap();
        let old_day = (Utc::now() - chrono::Duration::days(40))
            .format("%Y%m%d")
            .to_string();
        let old_minute = format!("{old_day}1200");
        let old_minute_two = format!("{old_day}1300");
        let now_minute = Utc::now().format("%Y%m%d%H%M").to_string();
        let seed = |key_id: i64, period: String, requests: i64, tokens: i64, amount: i64| {
            sqlx::query(
                "INSERT INTO quota_usage (client_key_id, period, requests, tokens, amount_micros) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(key_id)
            .bind(period)
            .bind(requests)
            .bind(tokens)
            .bind(amount)
            .execute(&store.pool)
        };
        // Two finished minutes of a retained-gone day, the day row itself,
        // today's minute and a model row of the old minute.
        seed(key.id, old_minute.clone(), 2, 20, 0).await.unwrap();
        seed(key.id, old_minute_two.clone(), 3, 30, 0)
            .await
            .unwrap();
        seed(key.id, old_day.clone(), 1, 10, 5_000).await.unwrap();
        seed(key.id, now_minute.clone(), 1, 7, 0).await.unwrap();
        sqlx::query(
            "INSERT INTO quota_model_usage (client_key_id, model, period, requests, tokens) VALUES (?, 'm', ?, 2, 20)",
        )
        .bind(key.id)
        .bind(&old_minute)
        .execute(&store.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO quota_model_usage (client_key_id, model, period, requests, tokens) VALUES (?, 'm', ?, 1, 7)",
        )
        .bind(key.id)
        .bind(&now_minute)
        .execute(&store.pool)
        .await
        .unwrap();

        // days = 0 keeps everything, like the request-body retention.
        assert_eq!(store.prune_quota_usage(0).await.unwrap(), 0);

        let deleted = store.prune_quota_usage(30).await.unwrap();
        // The two old minute rows were folded away, the old model row deleted.
        assert_eq!(deleted, 3);

        // The all-time totals a token_limit is enforced against are intact:
        // the two minutes folded into their day row.
        let day_row: (i64, i64, i64) = sqlx::query_as(
            "SELECT requests, tokens, amount_micros FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key.id)
        .bind(&old_day)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(day_row, (6, 60, 5_000));

        // Today's minute is untouched and the old minutes are gone.
        let remaining: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT period, requests, tokens FROM quota_usage WHERE client_key_id = ? ORDER BY period",
        )
        .bind(key.id)
        .fetch_all(&store.pool)
        .await
        .unwrap();
        // Only the folded day row and the current minute remain; a day row
        // for today was never created, so nothing holds an empty bucket.
        assert_eq!(
            remaining,
            vec![(old_day, 6, 60), (now_minute.clone(), 1, 7)]
        );
        let models: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT period, requests, tokens FROM quota_model_usage WHERE client_key_id = ?",
        )
        .bind(key.id)
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(models, vec![(now_minute, 1, 7)]);
    }

    #[tokio::test]
    async fn quota_retention_keeps_minutes_of_open_reservations_settleable() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("quota-open-res.db"))
            .await
            .unwrap();
        let key = store
            .create_client_key(crate::UpsertClientKey {
                name: "open".into(),
                models: vec!["*".into()],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap();
        // A reservation admitted 40 days ago (a long streaming request whose
        // upstream keeps producing within the idle window) still settles
        // today. The sweep must not fold that minute away: settlement writes
        // its token delta to the original minute rows (#617 review).
        let started = Utc::now() - chrono::Duration::days(40);
        let reservation = store
            .reserve_quota_at(key.id, Some("m"), 10, 0, started, "res-open".into())
            .await
            .unwrap();
        let minute = started.format("%Y%m%d%H%M").to_string();
        let day = started.format("%Y%m%d").to_string();
        // The reserved minute exists with the 10-token estimate.
        let seeded: (i64, i64) = sqlx::query_as(
            "SELECT requests, tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key.id)
        .bind(&minute)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(seeded, (1, 10));

        // The sweep skips the minute: nothing folded, nothing deleted.
        assert_eq!(store.prune_quota_usage(30).await.unwrap(), 0);
        let still: (i64, i64) = sqlx::query_as(
            "SELECT requests, tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key.id)
        .bind(&minute)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(still, (1, 10));

        // The late settlement lands on the original rows: the all-time
        // counter reaches the actual 12 tokens and the model-minute row
        // carries the delta.
        assert!(
            store
                .settle_quota_amount(&reservation, 12, 0)
                .await
                .unwrap()
        );
        let settled: (i64, i64) = sqlx::query_as(
            "SELECT requests, tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key.id)
        .bind(&minute)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(settled, (1, 12));
        let model_minute: (i64, i64) = sqlx::query_as(
            "SELECT requests, tokens FROM quota_model_usage WHERE client_key_id = ? AND model = 'm' AND period = ?",
        )
        .bind(key.id)
        .bind(&minute)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(model_minute, (1, 12));

        // After the reservation settles, the next sweep folds the minute.
        assert!(store.prune_quota_usage(30).await.unwrap() >= 1);
        let folded: Option<(i64, i64)> = sqlx::query_as(
            "SELECT requests, tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key.id)
        .bind(&minute)
        .fetch_optional(&store.pool)
        .await
        .unwrap();
        assert!(folded.is_none());
        let day_total: (i64, i64) = sqlx::query_as(
            "SELECT requests, tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
        )
        .bind(key.id)
        .bind(&day)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(day_total, (1, 12));
    }
}
