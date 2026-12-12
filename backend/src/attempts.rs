use crate::{ProviderProtocol, Store};
use serde_json::{Value, json};
use sqlx::{Any, QueryBuilder, Row};

#[derive(Default)]
pub struct ChannelErrorFilter<'a> {
    pub provider_id: Option<i64>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub http_status: Option<i64>,
    pub before_id: Option<i64>,
    pub limit: Option<i64>,
}

impl Store {
    pub async fn channel_errors(&self, filter: ChannelErrorFilter<'_>) -> Result<Value, String> {
        let limit = filter.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err("limit must be between 1 and 100".into());
        }
        let mut query = QueryBuilder::<Any>::new(
            "SELECT a.id, a.request_id, a.provider_id, p.name AS provider, a.model, a.status, \
             a.error, a.latency_ms, a.created_at, r.route, r.status AS request_status, \
             r.model AS requested_model, EXISTS(SELECT 1 FROM request_bodies b WHERE b.request_id = r.id) AS has_body \
             FROM attempts a JOIN requests r ON r.id = a.request_id \
             JOIN providers p ON p.id = a.provider_id \
             WHERE a.error IS NOT NULL AND a.status IN ('retry', 'failed')",
        );
        if let Some(id) = filter.provider_id {
            if id <= 0 {
                return Err("provider_id must be positive".into());
            }
            query.push(" AND a.provider_id = ").push_bind(id);
        }
        if let Some(provider) = filter.provider {
            query.push(" AND p.name = ").push_bind(provider);
        }
        if let Some(model) = filter.model {
            query.push(" AND a.model = ").push_bind(model);
        }
        if let Some(status) = filter.http_status {
            if !(100..=599).contains(&status) {
                return Err("http_status must be between 100 and 599".into());
            }
            query
                .push(" AND a.error LIKE ")
                .push_bind(format!("upstream HTTP {status} %"));
        }
        if let Some(id) = filter.before_id {
            if id <= 0 {
                return Err("before_id must be positive".into());
            }
            query.push(" AND a.id < ").push_bind(id);
        }
        query
            .push(" ORDER BY a.id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        let next = if rows.len() > limit as usize {
            rows.pop();
            rows.last().map(|row| row.get::<i64, _>("id"))
        } else {
            None
        };
        let errors: Vec<Value> = rows
            .into_iter()
            .map(|row| {
                let error: &str = row.get("error");
                let status = error
                    .strip_prefix("upstream HTTP ")
                    .and_then(|value| value.split_once(' '))
                    .and_then(|(code, _)| code.parse::<u16>().ok());
                json!({
                    "attempt_id": row.get::<i64, _>("id"),
                    "request_id": row.get::<&str, _>("request_id"),
                    "provider_id": row.get::<i64, _>("provider_id"),
                    "provider": row.get::<&str, _>("provider"),
                    "model": row.get::<&str, _>("model"),
                    "requested_model": row.get::<&str, _>("requested_model"),
                    "status": row.get::<&str, _>("status"),
                    "request_status": row.get::<&str, _>("request_status"),
                    "route": row.get::<Option<&str>, _>("route"),
                    "has_body": row.get::<bool, _>("has_body"),
                    "http_status": status,
                    "error": error,
                    "latency_ms": row.get::<i64, _>("latency_ms"),
                    "created_at": row.get::<&str, _>("created_at"),
                })
            })
            .collect();
        Ok(json!({"errors": errors, "next_before_id": next}))
    }

    pub async fn attempts(
        &self,
        request_id: &str,
    ) -> Result<Vec<crate::observability::AttemptRecord>, String> {
        let rows = sqlx::query("SELECT id, request_id, provider_id, provider_key_id, model, status, error, input_tokens, output_tokens, latency_ms, created_at FROM attempts WHERE request_id = ? ORDER BY id").bind(request_id).fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| crate::observability::AttemptRecord {
                id: row.get("id"),
                request_id: row.get("request_id"),
                provider_id: row.get("provider_id"),
                provider_key_id: row.get("provider_key_id"),
                model: row.get("model"),
                status: row.get("status"),
                error: row.get("error"),
                input_tokens: row.get("input_tokens"),
                output_tokens: row.get("output_tokens"),
                latency_ms: row.get("latency_ms"),
                created_at: row.get("created_at"),
            })
            .collect())
    }
    pub fn provider_protocol(value: &str) -> Result<ProviderProtocol, String> {
        match value {
            "openai" => Ok(ProviderProtocol::OpenAI),
            "anthropic" => Ok(ProviderProtocol::Anthropic),
            "gemini" => Ok(ProviderProtocol::Gemini),
            "openai-responses" => Ok(ProviderProtocol::OpenAIResponses),
            _ => Err("unknown protocol".into()),
        }
    }
}
