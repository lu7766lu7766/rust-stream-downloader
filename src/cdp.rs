//! 極簡 Chrome DevTools Protocol 用戶端（單一 WebSocket，支援 flatten session）。
use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct Cdp {
    out: mpsc::UnboundedSender<Message>,
    next_id: AtomicU64,
    pending: Pending,
    events: broadcast::Sender<Event>,
    closed: Arc<AtomicBool>,
}

impl Cdp {
    pub async fn connect(ws_url: &str) -> Result<Arc<Cdp>> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url).await?;
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let pending: Pending = Default::default();
        let (ev_tx, _) = broadcast::channel::<Event>(8192);
        let closed = Arc::new(AtomicBool::new(false));

        tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });

        let p2 = pending.clone();
        let ev2 = ev_tx.clone();
        let c2 = closed.clone();
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t,
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => continue,
                };
                let v: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
                    let tx = p2.lock().unwrap().remove(&id);
                    if let Some(tx) = tx {
                        let r = if let Some(e) = v.get("error") {
                            Err(e
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("CDP error")
                                .to_string())
                        } else {
                            Ok(v.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let _ = tx.send(r);
                    }
                } else if let Some(method) = v.get("method").and_then(|m| m.as_str()) {
                    let _ = ev2.send(Event {
                        method: method.to_string(),
                        params: v.get("params").cloned().unwrap_or(Value::Null),
                        session_id: v
                            .get("sessionId")
                            .and_then(|s| s.as_str())
                            .map(String::from),
                    });
                }
            }
            c2.store(true, Ordering::SeqCst);
            let drained: Vec<_> = p2.lock().unwrap().drain().collect();
            for (_, tx) in drained {
                let _ = tx.send(Err("與瀏覽器的連線已關閉".into()));
            }
            let _ = ev2.send(Event {
                method: "__closed".into(),
                params: Value::Null,
                session_id: None,
            });
        });

        Ok(Arc::new(Cdp {
            out: out_tx,
            next_id: AtomicU64::new(1),
            pending,
            events: ev_tx,
            closed,
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        self.call_timeout(method, params, session, Duration::from_secs(20))
            .await
    }

    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        dur: Duration,
    ) -> Result<Value> {
        if self.is_closed() {
            bail!("與瀏覽器的連線已關閉");
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if self.out.send(Message::Text(msg.to_string())).is_err() {
            self.pending.lock().unwrap().remove(&id);
            bail!("與瀏覽器的連線已關閉");
        }
        match tokio::time::timeout(dur, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(anyhow!("{method}: {e}")),
            Ok(Err(_)) => Err(anyhow!("與瀏覽器的連線已關閉")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(anyhow!("{method}: 等待回應逾時"))
            }
        }
    }
}
