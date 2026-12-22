use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

#[derive(Clone, Default)]
pub struct Maintenance(Arc<Inner>);
#[derive(Default)]
struct Inner {
    activity: Mutex<ActivityState>,
    operation: AtomicBool,
}
#[derive(Default)]
struct ActivityState {
    closed: bool,
    active: usize,
}

pub struct Activity(Maintenance);
impl Drop for Activity {
    fn drop(&mut self) {
        self.0.0.activity.lock().unwrap().active -= 1;
    }
}
pub struct OperationGuard(Maintenance);
#[derive(Debug)]
pub struct OperationBusy;
impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.0.0.operation.store(false, Ordering::Release);
    }
}
pub struct FreezeGuard {
    maintenance: Maintenance,
    reopen: bool,
}
impl FreezeGuard {
    pub fn keep_closed(mut self) {
        self.reopen = false;
    }
}
impl Drop for FreezeGuard {
    fn drop(&mut self) {
        if self.reopen {
            self.maintenance.0.activity.lock().unwrap().closed = false;
        }
    }
}
impl Maintenance {
    pub fn try_operation(&self) -> Result<OperationGuard, OperationBusy> {
        self.0
            .operation
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| OperationGuard(self.clone()))
            .map_err(|_| OperationBusy)
    }
    pub fn try_activity(&self) -> Option<Activity> {
        let mut state = self.0.activity.lock().unwrap();
        if state.closed {
            return None;
        }
        state.active += 1;
        Some(Activity(self.clone()))
    }
    // Continuations already admitted before freeze keep the drain open until
    // their durable writes finish, including cancellation and completion hooks.
    pub fn track(&self) -> Activity {
        self.0.activity.lock().unwrap().active += 1;
        Activity(self.clone())
    }
    pub fn is_closed(&self) -> bool {
        self.0.activity.lock().unwrap().closed
    }
    pub async fn enter(&self, limit: Duration) -> Result<FreezeGuard, String> {
        {
            let mut state = self.0.activity.lock().unwrap();
            if state.closed {
                return Err("database maintenance is already active".into());
            }
            state.closed = true;
        }
        let guard = FreezeGuard {
            maintenance: self.clone(),
            reopen: true,
        };
        let drain = async {
            loop {
                if self.0.activity.lock().unwrap().active == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(limit, drain)
            .await
            .map_err(|_| "active requests did not drain; database switch cancelled".to_string())?;
        Ok(guard)
    }
}

pub async fn gate(
    axum::extract::State(state): axum::extract::State<crate::server::AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();
    // Static shell, health and capability status survive session/database changes.
    // Authenticated database controls acquire their own exclusive operation.
    let exempt = path == "/api/v1/database"
        || path == "/api/v1/database/prepare"
        || path == "/api/v1/database/test"
        || path.starts_with("/api/v1/database-transition/")
        || path.starts_with("/api/v1/backups/import/")
        || path.starts_with("/api/v1/backups/restore/")
        || path == "/api/v1/version"
        || path == "/api/v1/events"
        || (!path.starts_with("/api/")
            && !path.starts_with("/v1/")
            && !path.starts_with("/v1beta/")
            && !path.starts_with("/suno/")
            && path != "/mcp");
    // Idle MCP transports do not own work; dispatch tracks session-owned tools.
    if path == "/mcp" && !state.maintenance().is_closed() {
        return next.run(request).await;
    }
    if exempt {
        return next.run(request).await;
    }
    let Some(activity) = state.maintenance().try_activity() else {
        let mut response = crate::server::error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "database maintenance in progress",
        );
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, "5".parse().unwrap());
        return response;
    };
    let response = next.run(request).await;
    let (parts, body) = response.into_parts();
    use futures_util::StreamExt;
    let mut stream = body.into_data_stream();
    let stream = async_stream::stream! {
        let _activity = activity;
        while let Some(chunk) = stream.next().await { yield chunk; }
    };
    axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

pub async fn restart_current(state: &crate::server::AppState) -> Result<(), String> {
    let binary = std::env::current_exe().map_err(|_| "current executable unavailable")?;
    state.tunnels.pause().await;
    state.proxies.set_ready(Default::default());
    let result = crate::self_update::restart_process(
        &binary,
        &state.frontend_directory,
        &state.data_directory,
    );
    // exec/spawn only return on error; the supervisor may resume after rollback.
    result.map_err(|_| "gateway restart failed".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn drain_keeps_existing_activity_and_reopens_after_timeout() {
        let gate = Maintenance::default();
        let active = gate.try_activity().unwrap();
        assert!(gate.enter(Duration::from_millis(20)).await.is_err());
        assert!(!gate.is_closed());
        drop(active);
        let freeze = gate.enter(Duration::from_millis(20)).await.unwrap();
        assert!(gate.try_activity().is_none());
        drop(freeze);
        assert!(gate.try_activity().is_some());
    }
    #[tokio::test]
    async fn cancelled_drain_reopens_and_operations_are_exclusive() {
        let gate = Maintenance::default();
        let op = gate.try_operation().unwrap();
        assert!(gate.try_operation().is_err());
        drop(op);
        assert!(gate.try_operation().is_ok());
        let _active = gate.track();
        let mut future = Box::pin(gate.enter(Duration::from_secs(60)));
        assert!(futures_util::poll!(&mut future).is_pending());
        assert!(gate.is_closed());
        drop(future);
        assert!(!gate.is_closed());
    }
}
