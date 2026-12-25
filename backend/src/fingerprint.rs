use crate::{Provider, Store, server::AppState};
use serde_json::{Value, json};
use sqlx::Row;

const SAMPLE_COUNT: usize = 3;
/// Total budget for one challenge. The reply is ~300 numbers and a reasoning
/// model thinks first, so this is far above the gateway's first-byte budget.
pub const CHALLENGE_TIMEOUT_SECONDS: u64 = 300;
const REFERENCE_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
static DETECTOR: tokio::sync::OnceCell<std::sync::Arc<lmfpd::Detector>> =
    tokio::sync::OnceCell::const_new();

/// Where the reference bank comes from. `SEPIA_FINGERPRINT_SOURCE` replaces the
/// published URLs with one mirror base URL (ending in `/`) or a local directory
/// holding `unified_bank.json` + `shared_detector.bin` for offline/intranet
/// gateways. The download cache lives under the data directory so container
/// restarts keep it (the SDK default is an OS cache dir that a home-less
/// container user cannot write). SDK downloads honor the standard
/// `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` environment variables; they do not go
/// through the gateway proxy pool. One detector is loaded per process: the
/// first successful load fixes the source until restart.
fn load_options(data_directory: &std::path::Path) -> lmfpd::LoadOptions {
    let mut options = lmfpd::LoadOptions {
        cache: data_directory.join("fingerprint").join("data.bin"),
        ..lmfpd::LoadOptions::default()
    };
    if let Ok(source) = std::env::var("SEPIA_FINGERPRINT_SOURCE") {
        let source = source.trim();
        if !source.is_empty() {
            options.sources = vec![source.to_string()];
        }
    }
    options
}

/// Run the SDK's challenge generator and offline scorer against one configured
/// provider channel. Requests use the same probe path as route testing, so
/// proxy pools, provider keys, endpoint selection and protocol fallbacks stay
/// consistent with inference without creating request-log or quota records.
pub async fn detect(state: &AppState, provider: &Provider, model: &str) -> Result<Value, String> {
    let detector = DETECTOR
        .get_or_try_init(|| async {
            let loaded = tokio::time::timeout(
                REFERENCE_LOAD_TIMEOUT,
                tokio::task::spawn_blocking({
                    let options = load_options(&state.data_directory);
                    move || {
                        lmfpd::Detector::load(&options)
                            .map(std::sync::Arc::new)
                            .map_err(|error| error.to_string())
                    }
                }),
            )
            .await
            .map_err(|_| "fingerprint data loader timed out".to_string())?
            .map_err(|error| format!("fingerprint data loader failed: {error}"))??;
            Ok::<_, String>(loaded)
        })
        .await
        .map_err(|error| format!("could not load model fingerprint data: {error}"))?;

    let challenges = lmfpd::generate_challenges(SAMPLE_COUNT).map_err(|error| error.to_string())?;
    let mut outputs = Vec::with_capacity(challenges.len());
    let mut samples = Vec::with_capacity(challenges.len());
    let mut has_truncated_sample = false;

    for challenge in challenges {
        let expected_count = challenge.expected_count;
        let outcome =
            crate::probe::probe_prompt_for(state, provider, model, &challenge.prompt).await?;
        let text = outcome
            .full_reply
            .clone()
            .or(outcome.reply.clone())
            .unwrap_or_default();
        let count = lmfpd::parse_numbers(&text).len() as u64;
        let (state, truncated) = sample_state(outcome.ok, outcome.truncated);
        has_truncated_sample |= truncated;
        outputs.push(lmfpd::Output {
            text,
            expected_count,
        });
        samples.push(json!({
            "state": state,
            "count": count,
            "expected_count": expected_count,
            "first_byte_ms": outcome.response_ms.or_else(|| outcome.ok.then_some(outcome.latency_ms)),
            "response_model": null,
            "response_id": null,
            "error": outcome.error,
        }));
    }

    let (analysis, error) =
        score_outputs(has_truncated_sample, || detector.analyze(&outputs, false));
    Ok(json!({
        "model": model,
        "built_at": detector.built_at(),
        "samples": samples,
        "analysis": analysis,
        "error": error,
    }))
}

const TRUNCATED_SCORE_ERROR: &str =
    "one or more fingerprint challenges were truncated; reference scoring skipped";

fn sample_state(ok: bool, truncated: bool) -> (&'static str, bool) {
    if !ok {
        ("failed", false)
    } else if truncated {
        ("truncated", true)
    } else {
        ("complete", false)
    }
}

fn score_outputs<T, E>(
    has_truncated_sample: bool,
    score: impl FnOnce() -> Result<T, E>,
) -> (Option<T>, Option<String>)
where
    E: std::fmt::Display,
{
    if has_truncated_sample {
        (None, Some(TRUNCATED_SCORE_ERROR.to_string()))
    } else {
        match score() {
            Ok(analysis) => (Some(analysis), None),
            Err(error) => (None, Some(error.to_string())),
        }
    }
}

/// How many tests of one provider model the history keeps.
pub const RUN_HISTORY: i64 = 20;
/// Candidates kept in a stored analysis; the console shows the first five.
const STORED_CANDIDATES: usize = 20;

/// One stored test. `response` has the shape of the live diagnosis, so the
/// console renders a stored test exactly like a fresh one.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FingerprintRun {
    pub id: i64,
    pub provider_id: i64,
    pub model: String,
    /// The SDK decision, or `failed` when the test produced no analysis.
    pub decision: String,
    pub prediction: String,
    pub prediction_name: String,
    /// `None` when the SDK gave no confidence.
    pub probability: Option<f64>,
    pub error: Option<String>,
    pub response: Value,
    pub created_at: String,
}

/// The copy of a finished diagnosis that is kept as history: the top
/// [`STORED_CANDIDATES`] candidates, so a stored test is bounded on every
/// SQL backend.
pub fn stored_response(value: &Value) -> Value {
    let mut stored = value.clone();
    if let Some(results) = stored
        .pointer_mut("/analysis/results")
        .and_then(Value::as_array_mut)
    {
        results.truncate(STORED_CANDIDATES);
    }
    stored
}

/// The history entry of a test that failed before it produced a diagnosis.
pub fn failure_response(model: &str, message: &str) -> Value {
    json!({
        "model": model,
        "built_at": null,
        "samples": [],
        "analysis": null,
        "error": message,
    })
}

/// `(decision, prediction, prediction_name, probability in basis points,
/// error)` as read from a stored response.
fn run_summary(response: &Value) -> (String, String, String, Option<i64>, Option<String>) {
    let analysis = response.get("analysis");
    let text = |key: &str| {
        analysis
            .and_then(|analysis| analysis.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let decision = match analysis
        .and_then(|analysis| analysis.get("decision"))
        .and_then(Value::as_str)
    {
        Some(decision) if !decision.is_empty() => decision.to_string(),
        _ => "failed".to_string(),
    };
    let probability_bps = analysis
        .and_then(|analysis| analysis.get("probability"))
        .and_then(Value::as_f64)
        .filter(|probability| probability.is_finite())
        .map(|probability| (probability * 10_000.0).round().clamp(0.0, 10_000.0) as i64);
    let error = response
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
        .map(str::to_string);
    (
        decision,
        text("prediction"),
        text("prediction_name"),
        probability_bps,
        error,
    )
}

impl Store {
    /// Stores one attempted test — a failed one included — and keeps only the
    /// newest [`RUN_HISTORY`] tests of that provider model.
    pub async fn record_fingerprint_run(
        &self,
        provider_id: i64,
        model: &str,
        response: &Value,
    ) -> Result<(), String> {
        let (decision, prediction, prediction_name, probability_bps, error) = run_summary(response);
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("INSERT INTO model_fingerprint_runs (provider_id, model, decision, prediction, prediction_name, probability_bps, error, response, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(provider_id)
            .bind(model)
            .bind(&decision)
            .bind(&prediction)
            .bind(&prediction_name)
            .bind(probability_bps)
            .bind(error.as_deref())
            .bind(response.to_string())
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let cutoff = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM model_fingerprint_runs WHERE provider_id = ? AND model = ? ORDER BY id DESC LIMIT 1 OFFSET ?",
        )
        .bind(provider_id)
        .bind(model)
        .bind(RUN_HISTORY - 1)
        .fetch_optional(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(cutoff) = cutoff {
            sqlx::query(
                "DELETE FROM model_fingerprint_runs WHERE provider_id = ? AND model = ? AND id < ?",
            )
            .bind(provider_id)
            .bind(model)
            .bind(cutoff)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    /// The stored tests of one provider model, newest first and at most
    /// [`RUN_HISTORY`].
    pub async fn fingerprint_runs(
        &self,
        provider_id: i64,
        model: &str,
    ) -> Result<Vec<FingerprintRun>, String> {
        let rows = sqlx::query("SELECT id, provider_id, model, decision, prediction, prediction_name, probability_bps, error, response, created_at FROM model_fingerprint_runs WHERE provider_id = ? AND model = ? ORDER BY id DESC LIMIT ?")
            .bind(provider_id)
            .bind(model)
            .bind(RUN_HISTORY)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.iter().map(Self::fingerprint_run_from_row).collect())
    }

    fn fingerprint_run_from_row(row: &sqlx::any::AnyRow) -> FingerprintRun {
        let stored: String = row.get("response");
        let basis_points: Option<i64> = row.get("probability_bps");
        FingerprintRun {
            id: row.get("id"),
            provider_id: row.get("provider_id"),
            model: row.get("model"),
            decision: row.get("decision"),
            prediction: row.get("prediction"),
            prediction_name: row.get("prediction_name"),
            probability: basis_points.map(|basis_points| basis_points as f64 / 10_000.0),
            error: row.get("error"),
            response: serde_json::from_str(&stored).unwrap_or(Value::Null),
            created_at: row.get("created_at"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RUN_HISTORY, TRUNCATED_SCORE_ERROR, failure_response, load_options, run_summary,
        sample_state, score_outputs, stored_response,
    };
    use serde_json::{Value, json};

    #[test]
    fn run_summary_reads_the_analysis_and_falls_back_to_failed() {
        let candidates: Vec<Value> = (0..25)
            .map(|index| json!({"model": format!("candidate-{index}")}))
            .collect();
        let scored = json!({
            "model": "m",
            "analysis": {
                "decision": "scored",
                "prediction": "p",
                "prediction_name": "P",
                "probability": 0.4321,
                "results": candidates,
            },
            "error": null,
        });
        assert_eq!(
            run_summary(&scored),
            ("scored".into(), "p".into(), "P".into(), Some(4321), None)
        );
        let failed = failure_response("m", "no key serves this model");
        let summary = run_summary(&failed);
        assert_eq!(summary.0, "failed");
        assert_eq!(summary.3, None);
        assert_eq!(summary.4.as_deref(), Some("no key serves this model"));
        // Stored tests keep a bounded candidate list; the limit is above the
        // five the console shows.
        let stored = stored_response(&scored);
        assert_eq!(
            stored["analysis"]["results"].as_array().unwrap().len(),
            RUN_HISTORY as usize
        );
        assert_eq!(
            scored["analysis"]["results"].as_array().unwrap().len(),
            25,
            "storing never changes the live diagnosis"
        );
    }

    #[test]
    fn load_options_cache_under_data_dir_and_source_override() {
        let dir = std::path::Path::new("data-root");
        let default = load_options(dir);
        assert_eq!(default.cache, dir.join("fingerprint").join("data.bin"));
        assert_eq!(default.sources.len(), 2);
        // Sequential env mutations inside one test: no other lib test reads
        // SEPIA_FINGERPRINT_SOURCE, so there is no cross-test race.
        unsafe { std::env::set_var("SEPIA_FINGERPRINT_SOURCE", "https://mirror.example/data/") };
        let mirror = load_options(dir);
        assert_eq!(mirror.sources, vec!["https://mirror.example/data/"]);
        assert_eq!(mirror.cache, dir.join("fingerprint").join("data.bin"));
        unsafe { std::env::set_var("SEPIA_FINGERPRINT_SOURCE", "/offline/bank") };
        assert_eq!(load_options(dir).sources, vec!["/offline/bank"]);
        unsafe { std::env::set_var("SEPIA_FINGERPRINT_SOURCE", "  ") };
        assert_eq!(load_options(dir).sources.len(), 2);
        unsafe { std::env::remove_var("SEPIA_FINGERPRINT_SOURCE") };
    }

    #[test]
    fn sample_state_marks_only_successful_length_limited_outputs_as_truncated() {
        assert_eq!(sample_state(false, true), ("failed", false));
        assert_eq!(sample_state(true, true), ("truncated", true));
        assert_eq!(sample_state(true, false), ("complete", false));
    }

    #[test]
    fn truncated_output_skips_reference_scoring() {
        let mut called = false;
        let (analysis, error) = score_outputs(true, || {
            called = true;
            Ok::<_, &str>(())
        });

        assert!(!called);
        assert!(analysis.is_none());
        assert_eq!(error.as_deref(), Some(TRUNCATED_SCORE_ERROR));
    }

    #[test]
    fn complete_output_propagates_scoring_result() {
        let (analysis, error) = score_outputs(false, || Ok::<_, &str>("scored"));
        assert_eq!(analysis, Some("scored"));
        assert_eq!(error, None);
    }
}
