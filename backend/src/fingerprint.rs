use crate::{Provider, server::AppState};
use serde_json::{Value, json};

const SAMPLE_COUNT: usize = 3;
const REFERENCE_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
static DETECTOR: tokio::sync::OnceCell<std::sync::Arc<lmfpd::Detector>> =
    tokio::sync::OnceCell::const_new();

/// Run the SDK's challenge generator and offline scorer against one configured
/// provider channel. Requests use the same probe path as route testing, so
/// proxy pools, provider keys, endpoint selection and protocol fallbacks stay
/// consistent with inference without creating request-log or quota records.
pub async fn detect(state: &AppState, provider: &Provider, model: &str) -> Result<Value, String> {
    let detector = DETECTOR
        .get_or_try_init(|| async {
            let loaded = tokio::time::timeout(
                REFERENCE_LOAD_TIMEOUT,
                tokio::task::spawn_blocking(|| {
                    lmfpd::Detector::load(&lmfpd::LoadOptions::default())
                        .map(std::sync::Arc::new)
                        .map_err(|error| error.to_string())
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

#[cfg(test)]
mod tests {
    use super::{TRUNCATED_SCORE_ERROR, sample_state, score_outputs};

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
