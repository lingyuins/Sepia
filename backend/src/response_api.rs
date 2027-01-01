use crate::{
    response_store::StoredResponse,
    server::{AppState, ProtocolCredential, error, extract_credential},
};
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
};

pub type ResponseTasks =
    std::sync::Arc<std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>;

struct ResponseTaskGuard {
    tasks: ResponseTasks,
    id: String,
}
impl Drop for ResponseTaskGuard {
    fn drop(&mut self) {
        self.tasks.lock().unwrap().remove(&self.id);
    }
}

fn response_id(id: &str) -> String {
    id.strip_prefix("resp_").unwrap_or(id).to_string()
}
const INPUT_ITEM_CURSOR_PREFIX: &str = "sepia_input_item_position:";
fn with_response_id(mut value: Value) -> Value {
    if let Some(id) = value.get("id").and_then(Value::as_str).map(str::to_owned)
        && !id.starts_with("resp_")
    {
        value["id"] = format!("resp_{id}").into();
    }
    value
}
fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "incomplete")
}

pub async fn create_response(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: IpAddr,
    body: Value,
    client_in: u64,
) -> Response {
    let client = match authenticate(&state, &headers, peer).await {
        Ok(client) => client,
        Err((status, message)) => return error(status, message),
    };
    let root = match body.as_object() {
        Some(root) => root.clone(),
        None => return error(StatusCode::BAD_REQUEST, "request must be a JSON object"),
    };
    let previous = root.get("previous_response_id").and_then(Value::as_str);
    let conversation = root.get("conversation").and_then(|value| {
        value
            .as_str()
            .or_else(|| value.get("id").and_then(Value::as_str))
    });
    if previous.is_some() && conversation.is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            "previous_response_id and conversation are mutually exclusive",
        );
    }
    let mut history = Vec::new();
    let mut model = root
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(id) = previous {
        match state.store.response(client.id, &response_id(id)).await {
            Ok(Some(previous)) => {
                if previous.status != "completed" || previous.response_json.is_none() {
                    return error(StatusCode::BAD_REQUEST, "previous response is not complete");
                }
                // request_json stores the normalized, expanded input used for
                // this response; input_items remains the current turn for the
                // input-items endpoint.
                match previous.request_json.get("input") {
                    Some(Value::Array(items)) => history.extend(items.iter().cloned()),
                    _ => history.extend(previous.input_items),
                }
                history.extend(previous.output_items);
                if model.is_empty() {
                    model = previous.model;
                }
            }
            Ok(None) => return error(StatusCode::NOT_FOUND, "previous response not found"),
            Err(_) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "response state unavailable",
                );
            }
        }
    }
    if let Some(id) = conversation {
        match state.store.conversation_history(client.id, id).await {
            Ok(Some(items)) => history.extend(items),
            Ok(None) => return error(StatusCode::NOT_FOUND, "conversation not found"),
            Err(_) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "conversation state unavailable",
                );
            }
        }
    }
    let background = root
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut body = body;
    if !root.contains_key("model") && !model.is_empty() {
        body["model"] = json!(model);
    }
    let input = match root.get("input") {
        Some(Value::String(input)) => vec![
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":input}]}),
        ],
        Some(Value::Array(items)) => items.clone(),
        None => Vec::new(),
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "input must be a string or item array",
            );
        }
    };
    if !history.is_empty() {
        history.extend(input.iter().cloned());
        body["input"] = Value::Array(history);
        body.as_object_mut().unwrap().remove("previous_response_id");
        body.as_object_mut().unwrap().remove("conversation");
        if let Some(instructions) = root.get("instructions") {
            body["instructions"] = instructions.clone();
        }
    }
    let store = root.get("store").and_then(Value::as_bool).unwrap_or(true);
    if previous.is_some() || conversation.is_some() {
        body["previous_response_id"] = previous.map(|id| json!(id)).unwrap_or(Value::Null);
        body["conversation"] = conversation
            .map(|id| json!({"id":id}))
            .unwrap_or(Value::Null);
    }
    let persistent = crate::responses::persistent_reasoning(&body);
    if persistent && let Err(message) = crate::responses::validate_persistent_request(&body) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let admission = if persistent && background {
        let Some(admission) = state.maintenance().track_interruptible() else {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "database maintenance in progress",
            );
        };
        Some(admission)
    } else {
        None
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let id_for_task = id.clone();
    let background_inbound = crate::server::InboundProtocol::OpenAIResponses;
    let background_state = state.clone();
    let background_headers = headers.clone();
    let background_body = body.clone();
    let background_peer = peer;
    let task_client = client.clone();
    let created_at = if store || background {
        match state
            .store
            .create_response(
                client.id,
                &response_id(&id),
                &model,
                background,
                conversation,
                previous,
                &body,
                &input,
            )
            .await
        {
            Ok(created_at) => created_at,
            Err(_) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "response state unavailable",
                );
            }
        }
    } else {
        chrono::Utc::now().timestamp()
    };
    // A disconnect can drop the request while the relay is still waiting for
    // its first usable output, before the streaming body owns a guard.
    let response_guard = crate::relay::ResponseGuard::new(
        state.store.clone(),
        (store || background).then(|| (client.id, id.clone())),
    );
    if background {
        let (activity, drain) = match admission {
            Some((activity, drain)) => (activity, Some(drain)),
            None => (state.maintenance().track(), None),
        };
        {
            let mut tasks = state.response_tasks.lock().unwrap();
            let cleanup = ResponseTaskGuard {
                tasks: state.response_tasks.clone(),
                id: id.clone(),
            };
            let task = tokio::spawn(async move {
                let _activity = activity;
                let _cleanup = cleanup;
                // Drop both guards before releasing the worker's activity.
                let admission_guard = response_guard;
                let _ = background_state
                    .store
                    .response_status(task_client.id, &response_id(&id_for_task), "in_progress")
                    .await;
                if let Some(stored) = background_state
                    .store
                    .response(task_client.id, &response_id(&id_for_task))
                    .await
                    .ok()
                    .flatten()
                {
                    let mut progress = placeholder(&stored);
                    progress["status"] = "in_progress".into();
                    let _ = background_state
                        .store
                        .update_response_json(
                            task_client.id,
                            &response_id(&id_for_task),
                            "in_progress",
                            &progress,
                        )
                        .await;
                }
                let response = crate::server::relay(
                    background_state,
                    background_headers,
                    background_inbound,
                    background_peer,
                    background_body,
                    client_in,
                    Some(crate::server::ResponseLifecycle {
                        client_key: task_client.id,
                        id: id_for_task,
                        created_at,
                        input_items: input,
                        drain,
                    }),
                )
                .await;
                admission_guard.finish_admission(response.status()).await;
            });
            tasks.insert(id.clone(), task);
        }
        let value = json!({"id":format!("resp_{id}"),"object":"response","created_at":created_at,"completed_at":null,"status":"queued","output":[],"model":model,"background":true,"store":store,"previous_response_id":previous,"conversation":conversation.map(|id| json!({"id":id})),"error":null,"incomplete_details":null,"usage":null,"tools":root.get("tools").cloned().unwrap_or(json!([])),"tool_choice":root.get("tool_choice").cloned().unwrap_or(json!("auto")),"parallel_tool_calls":root.get("parallel_tool_calls").cloned().unwrap_or(json!(true))});
        return Json(value).into_response();
    }
    let response = crate::server::relay(
        state,
        headers,
        crate::server::InboundProtocol::OpenAIResponses,
        peer,
        body,
        client_in,
        Some(crate::server::ResponseLifecycle {
            client_key: client.id,
            id,
            created_at,
            input_items: input,
            drain: None,
        }),
    )
    .await;
    response_guard.finish_admission(response.status()).await;
    response
}

pub async fn get_response(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let stored = match state.store.response(client.id, &response_id(&id)).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return error(StatusCode::NOT_FOUND, "response not found"),
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "response state unavailable",
            );
        }
    };
    if stored.request_json.get("store").and_then(Value::as_bool) == Some(false)
        && !stored.background
    {
        return error(StatusCode::NOT_FOUND, "response not found");
    }
    if query
        .get("stream")
        .and_then(|value| value.parse::<bool>().ok())
        == Some(true)
    {
        let after = query
            .get("starting_after")
            .and_then(|value| value.parse::<u64>().ok());
        let body = stored
            .stream_events
            .iter()
            .filter(|event| {
                after.is_none_or(|after| {
                    event["sequence_number"]
                        .as_u64()
                        .is_some_and(|sequence| sequence > after)
                })
            })
            .map(|event| {
                format!(
                    "event: {}\ndata: {}\n\n",
                    event
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("message"),
                    event
                )
            })
            .collect::<String>();
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(body))
            .unwrap();
    }
    match stored.response_json {
        Some(value) => Json(with_response_id(value)).into_response(),
        None => Json(placeholder(&stored)).into_response(),
    }
}
pub async fn cancel_response(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
) -> Response {
    let stored = match state.store.response(client.id, &response_id(&id)).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return error(StatusCode::NOT_FOUND, "response not found"),
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "response state unavailable",
            );
        }
    };
    if !stored.background {
        return error(
            StatusCode::BAD_REQUEST,
            "only background responses can be cancelled",
        );
    }
    let current = if terminal(&stored.status) {
        // A terminal outcome is final: cancelling a completed/failed response
        // returns it unchanged instead of overwriting the stored result.
        stored
    } else {
        match state
            .store
            .request_response_cancel(client.id, &response_id(&id))
            .await
        {
            Ok(true) => {
                let task = state
                    .response_tasks
                    .lock()
                    .unwrap()
                    .remove(&response_id(&id));
                if let Some(task) = task {
                    task.abort();
                    let _ = task.await;
                }
                // The guarded UPDATE already persisted status='cancelled' (and
                // the JSON status when a body exists); reflect it in the reply.
                let mut value = stored
                    .response_json
                    .clone()
                    .unwrap_or_else(|| placeholder(&stored));
                value["status"] = "cancelled".into();
                return Json(with_response_id(value)).into_response();
            }
            Ok(false) => {
                // The response reached a terminal state between the read and
                // the guarded cancel; report the persisted outcome, never
                // 'cancelled'.
                match state.store.response(client.id, &response_id(&id)).await {
                    Ok(Some(current)) => current,
                    Ok(None) => return error(StatusCode::NOT_FOUND, "response not found"),
                    Err(_) => {
                        return error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "response state unavailable",
                        );
                    }
                }
            }
            Err(_) => {
                // The cancel never persisted: surface the storage failure
                // instead of returning 200 with a stale non-terminal status.
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "response state unavailable",
                );
            }
        }
    };
    let value = current
        .response_json
        .clone()
        .unwrap_or_else(|| placeholder(&current));
    Json(with_response_id(value)).into_response()
}
pub async fn input_items(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let stored = match state.store.response(client.id, &response_id(&id)).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return error(StatusCode::NOT_FOUND, "response not found"),
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "response state unavailable",
            );
        }
    };
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let descending = query
        .get("order")
        .map(|order| order != "asc")
        .unwrap_or(true);
    let items = stored.input_items;
    let count = items.len();
    let unique_index = |id: &str| {
        let mut matches = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.get("id").and_then(Value::as_str) == Some(id));
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    };
    let order: Vec<usize> = if descending {
        (0..count).rev().collect()
    } else {
        (0..count).collect()
    };
    let cursor_for =
        |original_index: usize| match items[original_index].get("id").and_then(Value::as_str) {
            Some(id)
                if !id.is_empty()
                    && !id.starts_with(INPUT_ITEM_CURSOR_PREFIX)
                    && unique_index(id).is_some() =>
            {
                id.to_owned()
            }
            _ => format!("{INPUT_ITEM_CURSOR_PREFIX}{original_index}"),
        };
    let start = if let Some(after) = query.get("after") {
        let original_index = after
            .strip_prefix(INPUT_ITEM_CURSOR_PREFIX)
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&index| index < count)
            .or_else(|| unique_index(after));
        let Some(original_index) = original_index else {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid or ambiguous input item cursor",
            );
        };
        if descending {
            count - original_index
        } else {
            original_index + 1
        }
    } else {
        0
    };
    let end = (start + limit).min(order.len());
    let data: Vec<Value> = order[start..end]
        .iter()
        .map(|&index| items[index].clone())
        .collect();
    let first_id = (start < end).then(|| cursor_for(order[start]));
    let last_id = (start < end).then(|| cursor_for(order[end - 1]));
    Json(json!({"object":"list","data":data,"first_id":first_id,"last_id":last_id,"has_more":end < order.len()})).into_response()
}
pub async fn create_conversation(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Json(body): Json<Value>,
) -> Response {
    let items = match body.get("items") {
        None => Vec::new(),
        Some(value) => match value.as_array() {
            Some(items) => items.clone(),
            None => return error(StatusCode::BAD_REQUEST, "items must be an array"),
        },
    };
    if items.len() > 20 {
        return error(
            StatusCode::BAD_REQUEST,
            "a maximum of 20 items can be created",
        );
    }
    if items.iter().any(|item| !item.is_object()) {
        return error(
            StatusCode::BAD_REQUEST,
            "conversation items must be objects",
        );
    }
    match state
        .store
        .create_conversation(
            client.id,
            body.get("metadata").unwrap_or(&json!({})),
            &items,
        )
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
pub async fn get_conversation(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
) -> Response {
    match state.store.conversation(client.id, &id).await {
        Ok(Some(value)) => Json(value).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "conversation not found"),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
pub async fn update_conversation(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    match state
        .store
        .update_conversation(client.id, &id, body.get("metadata").unwrap_or(&json!({})))
        .await
    {
        Ok(true) => get_conversation(State(state), Extension(client), Path(id)).await,
        Ok(false) => error(StatusCode::NOT_FOUND, "conversation not found"),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
pub async fn delete_conversation(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
) -> Response {
    match state.store.delete_conversation(client.id, &id).await {
        Ok(true) => {
            Json(json!({"id":id,"object":"conversation.deleted","deleted":true})).into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "conversation not found"),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
pub async fn add_conversation_items(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    use crate::response_store::AppendConversationError;
    let items = body
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() || items.len() > 20 {
        return error(
            StatusCode::BAD_REQUEST,
            "between 1 and 20 items are required",
        );
    }
    match state
        .store
        .append_conversation_items(client.id, &id, &items)
        .await
    {
        Ok(inserted) => {
            Json(json!({"object":"list","data":inserted,"has_more":false})).into_response()
        }
        Err(AppendConversationError::InvalidItem(message)) => {
            error(StatusCode::BAD_REQUEST, message)
        }
        Err(AppendConversationError::NotFound) => {
            error(StatusCode::NOT_FOUND, "conversation not found")
        }
        Err(AppendConversationError::Storage(_)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
pub async fn list_conversation_items(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let descending = query
        .get("order")
        .map(|order| order != "asc")
        .unwrap_or(true);
    match state
        .store
        .conversation_items(
            client.id,
            &id,
            limit + 1,
            descending,
            query.get("after").map(String::as_str),
        )
        .await
    {
        Ok(Some(mut data)) => {
            let has_more = data.len() > limit as usize;
            data.truncate(limit as usize);
            let first_id = data
                .first()
                .and_then(|item| item.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            let last_id = data
                .last()
                .and_then(|item| item.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            Json(json!({"object":"list","data":data,"has_more":has_more,"first_id":first_id,"last_id":last_id})).into_response()
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "conversation not found"),
        Err(message)
            if message == crate::response_store::AMBIGUOUS_CONVERSATION_ITEM
                || message == crate::response_store::INVALID_CONVERSATION_ITEM_CURSOR =>
        {
            error(StatusCode::BAD_REQUEST, message)
        }
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
pub async fn delete_conversation_item(
    State(state): State<AppState>,
    Extension(client): Extension<crate::ClientKey>,
    Path((id, item)): Path<(String, String)>,
) -> Response {
    match state
        .store
        .delete_conversation_item(client.id, &id, &item)
        .await
    {
        Ok(Some(value)) => Json(value).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "conversation item not found"),
        Err(message) if message == crate::response_store::AMBIGUOUS_CONVERSATION_ITEM => {
            error(StatusCode::BAD_REQUEST, message)
        }
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversation state unavailable",
        ),
    }
}
async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    peer: IpAddr,
) -> Result<crate::ClientKey, (StatusCode, &'static str)> {
    let token = extract_credential(headers, ProtocolCredential::OpenAI, None)
        .map_err(|status| (status, "invalid or missing API credentials"))?;
    let client = crate::server::lookup_client(&state.store, &token).await?;
    let policy = state.store.client_policy(client.id).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "client policy unavailable",
        )
    })?;
    let ip = crate::client_ip::client_ip(headers, peer, state.trusted_proxy);
    // Answered like an unknown key: the response must not say the key exists.
    if !crate::Store::ip_allowed(&policy, ip) {
        return Err((StatusCode::UNAUTHORIZED, "invalid API key"));
    }
    Ok(client)
}

async fn authorize(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, request.headers(), peer.ip()).await {
        Ok(client) => {
            request.extensions_mut().insert(client);
            next.run(request).await
        }
        Err((status, message)) => error(status, message),
    }
}
fn placeholder(stored: &StoredResponse) -> Value {
    json!({"id":format!("resp_{}",stored.id),"object":"response","created_at":stored.created_at,"completed_at":stored.completed_at,"status":stored.status,"output":stored.output_items,"model":stored.model,"background":stored.background,"store":true,"previous_response_id":stored.previous_response_id,"conversation":stored.conversation_id.as_ref().map(|id| json!({"id":id})),"error":if stored.status == "failed" { json!({"code":"server_error","message":"Response execution failed"}) } else { Value::Null },"incomplete_details":null,"usage":null})
}
pub fn router(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v1/responses/{id}", get(get_response))
        .route("/v1/responses/{id}/cancel", post(cancel_response))
        .route("/v1/responses/{id}/input_items", get(input_items))
        .route("/v1/conversations", post(create_conversation))
        .route(
            "/v1/conversations/{id}",
            get(get_conversation)
                .post(update_conversation)
                .delete(delete_conversation),
        )
        .route(
            "/v1/conversations/{id}/items",
            post(add_conversation_items).get(list_conversation_items),
        )
        .route(
            "/v1/conversations/{id}/items/{item}",
            delete(delete_conversation_item),
        )
        .route_layer(middleware::from_fn_with_state(state, authorize))
}
