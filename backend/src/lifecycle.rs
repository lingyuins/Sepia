use crate::Store;
use sqlx::Row;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct RequestGuard {
    store: Store,
    request_id: String,
    reservation: String,
    admitted: bool,
    streaming_attempt: bool,
    // Disconnects can race the last usage frame or the settlement transaction.
    stream_usage: (u64, u64, Option<i64>),
    // Application-layer client bytes (from_client, to_client), persisted with
    // the terminal outcome. The relay sets them once the body is known.
    client_bytes: (u64, u64),
    started: std::time::Instant,
    completed: AtomicBool,
    events: crate::events::Events,
    observer: Option<CompletionObserver>,
    realtime: Option<crate::realtime::SharedSession>,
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

    pub(crate) fn remember_client_bytes(&mut self, from_client: u64, to_client: u64) {
        self.client_bytes = (from_client, to_client);
    }

    pub(crate) async fn reject(&self, status: &str) {
        if let Err(cause) = self
            .store
            .finish_request_with_cost(
                &self.request_id,
                status,
                0,
                0,
                None,
                self.elapsed_ms(),
                self.client_bytes.0,
                self.client_bytes.1,
            )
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
            stream_usage: (0, 0, None),
            client_bytes: (0, 0),
            completed: AtomicBool::new(false),
            events,
            observer: None,
            realtime: None,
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

    pub(crate) fn track_realtime(
        &mut self,
        summary: crate::realtime::SessionSummary,
    ) -> crate::realtime::SharedSession {
        let session = std::sync::Arc::new(std::sync::Mutex::new(summary));
        self.realtime = Some(session.clone());
        session
    }

    // Snapshot synchronously, including when a send or the commit itself was
    // cancelled. A retry must use the original reservation and terminal status.
    fn pending_outcome(&self) -> Outcome<'static> {
        // A cancelled stream keeps the usage it already reported.
        let (input_tokens, output_tokens, cost_micros) = self.stream_usage;
        let mut outcome = Outcome {
            status: "cancelled",
            input_tokens,
            output_tokens,
            cost_micros,
            latency_ms: self.elapsed_ms(),
            streaming_attempt: self.streaming_attempt,
            realtime: None,
            bytes_from_client: self.client_bytes.0,
            bytes_to_client: self.client_bytes.1,
        };
        if let Some(session) = &self.realtime {
            let snapshot = session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .settlement();
            outcome.status = snapshot.status;
            outcome.input_tokens = snapshot.input_tokens;
            outcome.output_tokens = snapshot.output_tokens;
            outcome.cost_micros = snapshot.cost_micros;
            outcome.realtime = Some(Box::new(snapshot));
        }
        outcome
    }

    pub(crate) async fn complete_realtime(&self) -> Result<(), String> {
        self.commit(self.pending_outcome(), None).await
    }

    pub async fn complete(
        &self,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
    ) -> Result<(), String> {
        self.complete_in(status, (input_tokens, output_tokens, cost_micros), None)
            .await
    }

    pub(crate) fn remember_stream_usage(&mut self, input: u64, output: u64, cost: Option<i64>) {
        self.stream_usage = (input, output, cost);
    }

    pub(crate) async fn complete_stream(
        &self,
        status: &str,
        response: Option<crate::database::DatabaseTransaction<'_>>,
    ) -> Result<(), String> {
        let Err(cause) = self.complete_in(status, self.stream_usage, response).await else {
            return Ok(());
        };
        // Log before awaiting the fallback: the downstream may disconnect.
        eprintln!(
            "stream settlement failed for {} ({status}): {}",
            self.request_id,
            crate::db_settings::sanitize_error(&cause)
        );
        // Retry the rolled-back charge once, without the success outcome.
        // A second failure must leave the reservation intact, not trigger a
        // third settlement as a client cancellation on Drop.
        let fallback = match status {
            "cancelled" => "cancelled",
            _ => "failed",
        };
        if let Err(retry) = self.complete_in(fallback, self.stream_usage, None).await {
            self.completed.store(true, Ordering::Release);
            eprintln!(
                "stream settlement fallback failed for {}: {}",
                self.request_id,
                crate::db_settings::sanitize_error(&retry)
            );
        }
        Err(cause)
    }

    async fn complete_in(
        &self,
        status: &str,
        (input_tokens, output_tokens, cost_micros): (u64, u64, Option<i64>),
        response: Option<crate::database::DatabaseTransaction<'_>>,
    ) -> Result<(), String> {
        self.commit(
            Outcome {
                status,
                input_tokens,
                output_tokens,
                cost_micros,
                latency_ms: self.elapsed_ms(),
                streaming_attempt: self.streaming_attempt,
                realtime: None,
                bytes_from_client: self.client_bytes.0,
                bytes_to_client: self.client_bytes.1,
            },
            response,
        )
        .await
    }

    async fn commit(
        &self,
        outcome: Outcome<'_>,
        response: Option<crate::database::DatabaseTransaction<'_>>,
    ) -> Result<(), String> {
        if self.completed.load(Ordering::Acquire) {
            return Ok(());
        }
        let committed = outcome
            .commit(
                &self.store,
                &self.request_id,
                &self.reservation,
                self.admitted,
                response,
            )
            .await?;
        self.completed.store(true, Ordering::Release);
        if !committed {
            return Err("request missing or already settled".into());
        }
        self.events.publish(crate::events::REQUESTS_CHANGED);
        if let Some(observer) = &self.observer {
            observer.observe(&self.request_id, outcome.status);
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
    realtime: Option<Box<crate::realtime::Settlement>>,
    bytes_from_client: u64,
    bytes_to_client: u64,
}

impl Outcome<'_> {
    async fn commit(
        &self,
        store: &Store,
        id: &str,
        reservation: &str,
        admitted: bool,
        response: Option<crate::database::DatabaseTransaction<'_>>,
    ) -> Result<bool, String> {
        let mut tx = match response {
            Some(tx) => tx,
            None => store
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|e| e.to_string())?,
        };
        let input = i64::try_from(self.input_tokens).map_err(|_| "invalid actual usage")?;
        let output = i64::try_from(self.output_tokens).map_err(|_| "invalid actual usage")?;
        let usage = input.checked_add(output).ok_or("invalid actual usage")?;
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
            self.bytes_from_client,
            self.bytes_to_client,
        )
        .await?;
        if let Some(realtime) = &self.realtime {
            realtime.finish_on(&mut tx, id).await?;
        }
        if self.streaming_attempt {
            sqlx::query(
                "UPDATE attempts SET status = 'cancelled', input_tokens = ?, output_tokens = ? WHERE request_id = ? AND status = 'streaming'",
            )
            .bind(input)
            .bind(output)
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
        let outcome = self.pending_outcome();
        let store = self.store.clone();
        let request_id = self.request_id.clone();
        let reservation = self.reservation.clone();
        let events = self.events.clone();
        let observer = self.observer.take();
        let activity = store.maintenance().track_finalization();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                // On cancellation this can be the first settlement attempt.
                // Retry the same snapshot and reservation only on write failure.
                let commit = || outcome.commit(&store, &request_id, &reservation, admitted, None);
                let mut result = commit().await;
                if outcome.realtime.is_some() {
                    for delay_ms in [50, 200] {
                        if result.is_ok() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        result = commit().await;
                    }
                }
                match result {
                    Ok(true) => {
                        events.publish(crate::events::REQUESTS_CHANGED);
                        if let Some(observer) = observer {
                            observer.observe(&request_id, outcome.status);
                        }
                    }
                    // The row is gone or was already settled elsewhere: the
                    // stored outcome is not this guard's, so nothing is observed.
                    Ok(false) => {}
                    Err(cause) => {
                        eprintln!("request settlement failed for {request_id}: {cause}");
                        return;
                    }
                }
                activity.finish_write();
            });
        }
    }
}
