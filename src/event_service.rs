use crate::worker::Worker;
use anyhow::{Context, Result};
use kakaotalk_mcp::{Events, Run};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub struct EventService {
    store: Option<Arc<Mutex<Events>>>,
    worker: Worker,
}

impl EventService {
    pub fn new(tunnel: bool, worker: Worker) -> Result<Self> {
        let store = if tunnel {
            let dir = match std::env::var_os("KAKAOTALK_STATE_DIR") {
                Some(path) => PathBuf::from(path),
                None => PathBuf::from(std::env::var_os("HOME").context("Missing HOME")?)
                    .join(".codex/plugins/data/kakaotalk"),
            };
            Some(Arc::new(Mutex::new(Events::open(&dir)?)))
        } else {
            None
        };
        Ok(Self { store, worker })
    }

    // Serialize access before entering the blocking pool. Webhook I/O must not stall stdio.
    async fn execute<T: Send + 'static>(
        &self,
        cancel: Option<CancellationToken>,
        op: impl FnOnce(&mut Events, Run) -> Result<T> + Send + 'static,
    ) -> Result<T, Option<Value>> {
        let mut store = self.store.as_ref().ok_or(None)?.clone().lock_owned().await;
        let worker = self.worker.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let mut detail = None;
            let mut run = |name: &str, args| {
                runtime
                    .block_on(worker.run(name, args, cancel.clone()))
                    .map_err(|error| {
                        detail = Some(error.detail().clone());
                        anyhow::anyhow!("KakaoTalk read failed")
                    })
            };
            op(&mut store, &mut run).map_err(|_| detail)
        })
        .await
        .map_err(|_| None)?
    }

    pub async fn recent(
        &self,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<Value, Option<Value>> {
        self.execute(Some(cancel), move |store, run| store.recent(args, run))
            .await
    }

    pub async fn rpc(&self, method: String, params: Value) -> Result<Value, Option<Value>> {
        self.execute(None, move |store, run| store.rpc(&method, params, run))
            .await
    }

    pub async fn tick(&self) {
        if self
            .execute(None, |store, run| store.tick(run))
            .await
            .is_err()
        {
            eprintln!("KakaoTalk event poll failed");
        }
    }
}
