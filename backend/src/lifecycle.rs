use crate::Store;
use sqlx::Row;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct RequestGuard {
    store: Store,
    request_id: String,
    reservation: String,
    admitted: bool,
    streaming_attempt: bool,
    started: std::time::Instant,
    completed: AtomicBool,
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
impl RequestGuard {
    /// The request ID is known before the reservation transaction starts. Drop can
    /// refund it even if the task is cancelled while the commit is in flight.
    pub fn pending(store: Store, request_id: String, events: crate::events::Events) -> Self {
        let mut guard = Self::new(store, request_id.clone(), request_id, events);
        guard.admitted = false;
        guard
    }

    pub(crate) async fn reserve(
        &mut self,
        key: i64,
        input: i64,
        output: i64,
    ) -> Result<(), String> {
        self.store
            .reserve_route_quota(self.reservation.clone(), key, input, output)
            .await?;
        self.admitted = true;
        Ok(())
    }

    pub(crate) fn elapsed_ms(&self) -> i64 {
        self.started.elapsed().as_millis() as i64
    }

    pub(crate) async fn reject(&self, status: &str) {
        if let Err(cause) = self
            .store
            .finish_request(&self.request_id, status, 0, 0, self.elapsed_ms())
            .await
        {
            eprintln!(
                "request rejection write failed for {}: {cause}",
                self.request_id
            );
            return;
        }
        self.completed.store(true, Ordering::Release);
        self.events.publish(crate::events::REQUESTS_CHANGED);
    }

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
            admitted: true,
            streaming_attempt: false,
            completed: AtomicBool::new(false),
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

    pub(crate) async fn begin_streaming_attempt(
        &mut self,
        attempt: crate::observability::NewAttempt<'_>,
    ) -> Result<i64, String> {
        // Drop can race the insert, before its id reaches the stream.
        self.streaming_attempt = true;
        let result = self.store.begin_streaming_attempt(attempt).await;
        self.streaming_attempt = result.is_ok();
        result
    }

    pub async fn complete(
        &self,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
    ) -> Result<(), String> {
        if self.completed.load(Ordering::Acquire) {
            return Ok(());
        }
        let outcome = Outcome {
            status,
            input_tokens,
            output_tokens,
            cost_micros,
            latency_ms: self.elapsed_ms(),
            streaming_attempt: self.streaming_attempt,
        };
        outcome
            .commit(
                &self.store,
                &self.request_id,
                &self.reservation,
                self.admitted,
            )
            .await?;
        self.completed.store(true, Ordering::Release);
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
struct Outcome<'a> {
    status: &'a str,
    input_tokens: u64,
    output_tokens: u64,
    cost_micros: Option<i64>,
    latency_ms: i64,
    streaming_attempt: bool,
}

impl Outcome<'_> {
    async fn commit(
        &self,
        store: &Store,
        id: &str,
        reservation: &str,
        admitted: bool,
    ) -> Result<bool, String> {
        let mut tx = store
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let usage = self
            .input_tokens
            .checked_add(self.output_tokens)
            .and_then(|n| i64::try_from(n).ok())
            .ok_or("invalid actual usage")?;
        if !Store::settle_quota_tx(
            &mut tx,
            reservation,
            usage,
            Some(self.cost_micros.unwrap_or_default()),
        )
        .await?
        {
            // Cancellation may race a completed commit. Never overwrite a terminal row.
            let Some(row) = sqlx::query("SELECT status, client_key_id FROM requests WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut tx)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(false);
            };
            if !matches!(row.get::<&str, _>("status"), "pending" | "routing") {
                return Ok(false);
            }
            if admitted && row.get::<Option<i64>, _>("client_key_id").is_some() {
                return Err("reservation not found".into());
            }
        }
        Store::finish_request_on(
            &mut tx,
            id,
            self.status,
            self.input_tokens,
            self.output_tokens,
            self.cost_micros,
            self.latency_ms,
        )
        .await?;
        if self.streaming_attempt {
            sqlx::query(
                "UPDATE attempts SET status = 'cancelled' WHERE request_id = ? AND status = 'streaming'",
            )
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(true)
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if self.completed.load(Ordering::Acquire) {
            return;
        }
        let admitted = self.admitted;
        let outcome = Outcome {
            status: "cancelled",
            input_tokens: 0,
            output_tokens: 0,
            cost_micros: None,
            latency_ms: self.elapsed_ms(),
            streaming_attempt: self.streaming_attempt,
        };
        let store = self.store.clone();
        let request_id = self.request_id.clone();
        let reservation = self.reservation.clone();
        let events = self.events.clone();
        let observer = self.observer.take();
        let activity = store.maintenance().track();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _activity = activity;
                match outcome
                    .commit(&store, &request_id, &reservation, admitted)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(cause) => {
                        eprintln!("request cancellation failed for {request_id}: {cause}");
                        return;
                    }
                }
                events.publish(crate::events::REQUESTS_CHANGED);
                if let Some(observer) = observer {
                    observer.observe(&request_id, "cancelled");
                }
            });
        }
    }
}
