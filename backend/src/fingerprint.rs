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
        let state = if !outcome.ok {
            "failed"
        } else if outcome.truncated {
            has_truncated_sample = true;
            "truncated"
        } else {
            "complete"
        };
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

    let (analysis, error) = if has_truncated_sample {
        (
            None,
            Some(
                "one or more fingerprint challenges were truncated; reference scoring skipped"
                    .to_string(),
            ),
        )
    } else {
        match detector.analyze(&outputs, false) {
            Ok(analysis) => (Some(analysis), None),
            Err(error) => (None, Some(error.to_string())),
        }
    };
    Ok(json!({
        "model": model,
        "built_at": detector.built_at(),
        "samples": samples,
        "analysis": analysis,
        "error": error,
    }))
}
