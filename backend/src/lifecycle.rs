use crate::Store;
use std::sync::{Arc, Mutex};

pub struct RequestGuard {
    store: Store,
    request_id: String,
    reservation: String,
    started: std::time::Instant,
    state: Arc<Mutex<GuardState>>,
    events: crate::events::Events,
    observer: Option<CompletionObserver>,
}

struct CompletionObserver {
    state: crate::server::AppState,
    model: String,
    stream: bool,
    provider_id: Option<i64>,
}

impl CompletionObserver {
    fn observe(&self, request_id: &str, status: &str) {
        crate::plugin::observe_completion(
            &self.state,
            serde_json::json!({
                "request_id": request_id,
                "model": self.model,
                "provider_id": self.provider_id,
                "success": status == "success",
                "status": status,
                "stream": self.stream,
            }),
        );
    }
}
#[derive(Clone)]
struct GuardState {
    completed: bool,
}
impl RequestGuard {
    pub fn new(
        store: Store,
        request_id: String,
        reservation: String,
        events: crate::events::Events,
    ) -> Self {
        Self {
            store,
            request_id,
            reservation,
            started: std::time::Instant::now(),
            state: Arc::new(Mutex::new(GuardState { completed: false })),
            events,
            observer: None,
        }
    }
    pub fn observe_completion(
        &mut self,
        state: crate::server::AppState,
        model: String,
        stream: bool,
    ) {
        self.observer = Some(CompletionObserver {
            state,
            model,
            stream,
            provider_id: None,
        });
    }

    pub fn observe_attempt(&mut self, provider_id: i64, model: &str) {
        if let Some(observer) = &mut self.observer {
            observer.provider_id = Some(provider_id);
            observer.model = model.to_owned();
        }
    }

    pub async fn complete(
        &self,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
    ) -> Result<(), String> {
        if self
            .state
            .lock()
            .map_err(|_| "request state poisoned")?
            .completed
        {
            return Ok(());
        }
        if !self
            .store
            .settle_quota_amount(
                &self.reservation,
                (input_tokens + output_tokens) as i64,
                cost_micros.unwrap_or_default(),
            )
            .await?
        {
            // A missing reservation is ambiguous: hard-deleting the client
            // key clears its open reservations (and nulls
            // requests.client_key_id in one transaction), but a normal
            // settle also deletes the row. Verify the key was actually
            // deleted before skipping quota settlement; a key that still
            // exists means the reservation was lost — fail loudly.
            if !self.store.request_key_deleted(&self.request_id).await? {
                return Err("reservation not found".into());
            }
        }
        self.store
            .finish_request_with_cost(
                &self.request_id,
                status,
                input_tokens,
                output_tokens,
                cost_micros,
                self.started.elapsed().as_millis() as i64,
            )
            .await?;
        // A streaming placeholder must never outlive its request's terminal
        // row (the stream concludes its own attempt before calling complete).
        let _ = self.store.cancel_streaming_attempts(&self.request_id).await;
        self.state
            .lock()
            .map_err(|_| "request state poisoned")?
            .completed = true;
        self.events.publish(crate::events::REQUESTS_CHANGED);
        if let Some(observer) = &self.observer {
            observer.observe(&self.request_id, status);
        }
        Ok(())
    }
    pub fn reservation(&self) -> &str {
        &self.reservation
    }
}
impl Drop for RequestGuard {
    fn drop(&mut self) {
        if self
            .state
            .lock()
            .map(|state| state.completed)
            .unwrap_or(true)
        {
            return;
        }
        let store = self.store.clone();
        let request_id = self.request_id.clone();
        let reservation = self.reservation.clone();
        let events = self.events.clone();
        let observer = self.observer.take();
        let activity = store.maintenance().track();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _activity = activity;
                match store.settle_quota(&reservation, 0).await {
                    Ok(true) => {}
                    Ok(false) if store.request_key_deleted(&request_id).await == Ok(true) => {}
                    _ => return,
                }
                if store
                    .finish_request(&request_id, "cancelled", 0, 0, 0)
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = store.cancel_streaming_attempts(&request_id).await;
                events.publish(crate::events::REQUESTS_CHANGED);
                if let Some(observer) = observer {
                    observer.observe(&request_id, "cancelled");
                }
            });
        }
    }
}
