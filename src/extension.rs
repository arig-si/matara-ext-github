use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        State as ExtractState,
        ws::{
            CloseFrame, Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
        },
    },
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};

use crate::{State, workbench};

const PROTOCOL_VERSION: i64 = 1;
const MAX_MESSAGE_BYTES: usize = 8_000_000;
const SILENCE_LIMIT: Duration = Duration::from_secs(90);
const STORAGE_TIMEOUT: Duration = Duration::from_secs(10);

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const INTERNAL_ERROR: i64 = -32603;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32000;
pub(crate) const UNKNOWN_WORKBENCH: i64 = -32004;

const PROTOCOL_FAULT: u16 = 1002;
const UNSUPPORTED_DATA: u16 = 1003;
const TOO_LARGE: u16 = 1009;
const NORMAL_CLOSURE: u16 = 1000;

#[derive(Debug)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: message.into(),
        }
    }
}

type Reply = Result<Value, RpcError>;

#[derive(Deserialize)]
struct Stored<T> {
    value: T,
}

pub(crate) struct Matara {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    next_id: AtomicU64,
}

impl Matara {
    pub async fn request(&self, method: &str, params: Value, limit: Duration) -> Reply {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending requests")
            .insert(id, sender);
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        match tokio::time::timeout(limit, receiver).await {
            Ok(reply) => reply
                .unwrap_or_else(|_| Err(RpcError::internal("The connection with Matara closed."))),
            Err(_) => {
                self.pending.lock().expect("pending requests").remove(&id);
                Err(RpcError::internal(format!(
                    "Matara did not answer within {} seconds.",
                    limit.as_secs()
                )))
            }
        }
    }

    pub async fn stored<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, RpcError> {
        let reply = self
            .request("storage/get", json!({"key": key}), STORAGE_TIMEOUT)
            .await?;
        let stored: Option<Stored<T>> = serde_json::from_value(reply)
            .map_err(|_| RpcError::internal("Matara sent an unreadable storage/get result."))?;
        Ok(stored.map(|stored| stored.value))
    }

    pub async fn store(&self, key: &str, value: Value, secret: bool) -> Result<(), RpcError> {
        let params = json!({"key": key, "value": value, "secret": secret});
        self.request("storage/set", params, STORAGE_TIMEOUT).await?;
        Ok(())
    }

    fn send(&self, message: Value) {
        let _ = self
            .outgoing
            .send(Message::Text(message.to_string().into()));
    }

    fn respond(&self, id: &Value, reply: Reply) {
        match reply {
            Ok(result) => self.send(json!({"jsonrpc": "2.0", "id": id, "result": result})),
            Err(error) => self.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": error.code, "message": error.message},
            })),
        }
    }

    fn refuse(&self, id: &Value, code: i64, message: &str) {
        self.respond(
            id,
            Err(RpcError {
                code,
                message: message.into(),
            }),
        );
    }

    fn close(&self, code: u16) {
        let _ = self.outgoing.send(Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        })));
    }

    fn resolve(&self, message: &serde_json::Map<String, Value>) -> Result<(), ()> {
        let result = message.get("result");
        let error = message.get("error");
        let id = message.get("id").ok_or(())?;
        let id_fits =
            id.is_string() || id.is_i64() || id.is_u64() || id.is_null() && error.is_some();
        let reply = match (result, error) {
            (Some(result), None) => Ok(result.clone()),
            (None, Some(error)) => Err(RpcError {
                code: error.get("code").and_then(Value::as_i64).ok_or(())?,
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown error")
                    .into(),
            }),
            _ => return Err(()),
        };
        if !id_fits || message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(());
        }
        let waiting = id
            .as_u64()
            .and_then(|id| self.pending.lock().expect("pending requests").remove(&id));
        if let Some(waiting) = waiting {
            let _ = waiting.send(reply);
        }
        Ok(())
    }
}

pub(crate) fn routes() -> Router<State> {
    Router::new().route("/matara", get(connect))
}

async fn connect(
    ExtractState(state): ExtractState<State>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    match upgrade {
        Ok(upgrade) => upgrade
            .max_message_size(2 * MAX_MESSAGE_BYTES)
            .on_upgrade(move |socket| serve(state, socket)),
        Err(rejection) => rejection.into_response(),
    }
}

async fn serve(state: State, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (outgoing, mut queued) = mpsc::unbounded_channel();
    let writer = tokio::spawn(async move {
        while let Some(message) = queued.recv().await {
            let last = matches!(message, Message::Close(_));
            if sink.send(message).await.is_err() || last {
                break;
            }
        }
    });
    let matara = Arc::new(Matara {
        outgoing,
        pending: Mutex::default(),
        next_id: AtomicU64::new(1),
    });
    let mut handlers = JoinSet::new();
    let mut initialized = false;

    while let Ok(Some(Ok(message))) = tokio::time::timeout(SILENCE_LIMIT, stream.next()).await {
        while handlers.try_join_next().is_some() {}
        let text = match message {
            Message::Text(text) => text,
            Message::Binary(_) => {
                matara.close(UNSUPPORTED_DATA);
                break;
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => continue,
        };
        if text.len() > MAX_MESSAGE_BYTES {
            matara.close(TOO_LARGE);
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            matara.refuse(&Value::Null, PARSE_ERROR, "Parse error");
            continue;
        };
        let Value::Object(mut object) = value else {
            matara.refuse(&Value::Null, INVALID_REQUEST, "Invalid Request");
            continue;
        };
        if !object.contains_key("method")
            && (object.contains_key("result") || object.contains_key("error"))
        {
            if matara.resolve(&object).is_err() {
                matara.close(PROTOCOL_FAULT);
                break;
            }
            continue;
        }
        let id = object.remove("id");
        let valid_id = id
            .as_ref()
            .is_none_or(|id| id.is_string() || id.is_i64() || id.is_u64());
        let method = object.get("method").and_then(Value::as_str);
        let (Some(method), true, Some("2.0")) = (
            method,
            valid_id,
            object.get("jsonrpc").and_then(Value::as_str),
        ) else {
            let id = id.filter(|_| valid_id).unwrap_or(Value::Null);
            matara.refuse(&id, INVALID_REQUEST, "Invalid Request");
            continue;
        };
        let Some(id) = id else { continue };
        let method = method.to_owned();
        let params = object.remove("params").unwrap_or(Value::Null);
        match method.as_str() {
            "initialize" if !initialized => {
                match params.get("protocolVersion").and_then(Value::as_i64) {
                    Some(PROTOCOL_VERSION) => {
                        initialized = true;
                        *state.matara.lock().expect("connection with Matara") =
                            Arc::downgrade(&matara);
                        let answer = json!({
                            "protocolVersion": PROTOCOL_VERSION,
                            "hooks": ["workbench/prepare"],
                            "title": "GitHub",
                            "ui": {"settings": "/settings"},
                        });
                        matara.respond(&id, Ok(answer));
                        tracing::info!("Matara connected");
                    }
                    Some(_) => {
                        matara.send(json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": UNSUPPORTED_PROTOCOL_VERSION,
                            "message": "Unsupported protocol version",
                            "data": {"supported": [PROTOCOL_VERSION]},
                        }}));
                        matara.close(NORMAL_CLOSURE);
                        break;
                    }
                    None => matara.refuse(&id, INVALID_PARAMS, "Invalid params"),
                }
            }
            "initialize" => matara.refuse(&id, INVALID_REQUEST, "Invalid Request"),
            "workbench/prepare" | "timer/fired" if initialized => {
                let (state, matara) = (state.clone(), matara.clone());
                handlers.spawn(async move {
                    let reply = if method == "timer/fired" {
                        workbench::renew(&state, &matara, params).await
                    } else {
                        workbench::prepare(&state, &matara, params).await
                    };
                    matara.respond(&id, reply);
                });
            }
            "workbench/prepare" | "timer/fired" => {
                matara.refuse(&id, INVALID_REQUEST, "Invalid Request")
            }
            _ => matara.refuse(&id, METHOD_NOT_FOUND, "Method not found"),
        }
    }

    handlers.shutdown().await;
    drop(matara);
    let _ = writer.await;
    tracing::info!("Matara disconnected");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unanswered_request_fails_and_is_forgotten() {
        let (outgoing, _queued) = mpsc::unbounded_channel();
        let matara = Matara {
            outgoing,
            pending: Mutex::default(),
            next_id: AtomicU64::new(1),
        };
        let error = matara
            .request("timer/create", json!({}), Duration::from_millis(10))
            .await
            .unwrap_err();
        assert_eq!(error.code, INTERNAL_ERROR);
        assert!(error.message.starts_with("Matara did not answer within"));
        assert!(matara.pending.lock().unwrap().is_empty());
    }
}
