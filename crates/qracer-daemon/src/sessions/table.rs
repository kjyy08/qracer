use super::*;

impl SessionTable {
    pub fn new(registry: AdapterRegistry, default_evidence_root: PathBuf) -> Self {
        SessionTable {
            registry,
            version: None,
            default_evidence_root,
            open: Mutex::new(HashMap::new()),
            closed: Mutex::new(HashMap::new()),
            owned: None,
            previous_daemon: None,
        }
    }

    /// Names the daemon before this one in `session_not_found` replies for
    /// sessions this daemon never had, when that daemon ended uncleanly.
    pub(crate) fn with_previous_daemon(mut self, previous: Option<PreviousDaemon>) -> Self {
        self.previous_daemon = previous;
        self
    }

    /// Records processes that adapters start in `ledger` (shared with the
    /// sandbox table: one file, one writer).
    pub fn with_owned(mut self, ledger: Arc<OwnedLedger>) -> Self {
        self.owned = Some(ledger);
        self
    }

    pub fn with_version(mut self, version: String) -> Self {
        self.version = Some(version);
        self
    }

    pub fn len(&self) -> usize {
        self.open.lock().expect("session table lock").len()
    }

    pub(super) fn get(&self, id: &SessionId) -> Result<Arc<AsyncMutex<Session>>> {
        self.open
            .lock()
            .expect("session table lock")
            .get(id)
            .cloned()
            .ok_or_else(|| {
                let known = self.closed.lock().expect("closed lock").contains_key(id);
                not_found_after(id, self.previous_daemon.as_ref().filter(|_| !known))
            })
    }

    pub async fn status(&self) -> Vec<SessionStatus> {
        let sessions: Vec<_> = self
            .open
            .lock()
            .expect("session table lock")
            .values()
            .cloned()
            .collect();
        let mut list = Vec::new();
        for session in sessions {
            let session = session.lock().await;
            if session.closed {
                continue;
            }
            list.push(SessionStatus {
                session: session.context.id.clone(),
                adapter: session.info.name.clone(),
                generation: session.observation.generation(),
                evidence_dir: session.evidence_dir(),
            });
        }
        list
    }

    pub async fn cleanup(&self, params: CleanupParams) -> Result<CleanupReply> {
        let ids: Vec<SessionId> = match (&params.session, params.all) {
            (Some(_), true) | (None, false) => {
                return Err(Error::invalid_args(
                    "cleanup needs exactly one of --session or --all",
                ));
            }
            (Some(id), false) => {
                return Ok(CleanupReply {
                    sessions: vec![self.cleanup_one(id).await?],
                });
            }
            (None, true) => self
                .open
                .lock()
                .expect("session table lock")
                .keys()
                .cloned()
                .collect(),
        };
        // --all and daemon shutdown: one failure must not stop the others.
        let mut results = Vec::new();
        for id in ids {
            match self.cleanup_one(&id).await {
                Ok(result) => results.push(result),
                Err(error) => results.push(CleanupEntry::failed(id, error)),
            }
        }
        Ok(CleanupReply { sessions: results })
    }

    async fn cleanup_one(&self, id: &SessionId) -> Result<CleanupEntry> {
        if let Some(previous) = self.closed.lock().expect("closed lock").get(id) {
            let mut previous = previous.clone();
            previous.already_closed = true;
            return Ok(previous);
        }
        let handle = self.get(id)?;
        let mut session = handle.lock().await;
        if session.closed {
            drop(session);
            return Box::pin(self.cleanup_one(id)).await;
        }
        session.finish_interrupted_action();
        let ts_start = now();
        let step_started = Instant::now();
        session.finish_recording().await;
        let adapter_started = Instant::now();
        let result = session
            .adapter
            .cleanup(CleanupRequest {
                session: session.context.clone(),
                state: session.state.clone(),
            })
            .await;
        let adapter_ms = adapter_started.elapsed().as_millis() as u64;
        let restored = result
            .as_ref()
            .ok()
            .filter(|o| !o.restored.is_empty())
            .map(|o| json!(o.restored));
        let timing_ms = json!({
            "total": step_started.elapsed().as_millis() as u64,
            "adapter": adapter_ms,
        });
        let result = result.map_err(|error| attach_error_timing(error, &timing_ms));
        session.record(
            "cleanup",
            json!({"session": id}),
            ts_start,
            &result,
            StepFields {
                restored,
                detail: Some(json!({"timing_ms": timing_ms})),
                ..StepFields::default()
            },
        );
        // The adapter's cleanup has run: the session is closed from here on,
        // even if the bundle cannot be finalized, so cleanup is never called
        // twice for it.
        let finalized = session.bundle.finalize();
        session.close();
        let mut data = CleanupEntry::closed(
            id.clone(),
            session.evidence_dir(),
            finalized.as_ref().ok().cloned(),
        );
        data.timing_ms = Some(timing_ms);
        data.recording = session.recording_summary.clone();
        match result {
            Ok(outcome) => {
                data.released = Some(outcome.released);
                data.restored = outcome.restored;
                // Kept after a failed cleanup: the next daemon may end it.
                if let Some(ledger) = &self.owned
                    && let Err(error) = ledger.remove(id.as_str())
                {
                    tracing::warn!(%error, session = %id, "cannot update the owned process record");
                }
            }
            Err(error) => data.error = Some(error),
        }
        if let Err(error) = finalized {
            data.evidence_error = Some(Error::adapter_failed(format!(
                "cannot finalize evidence bundle: {error}"
            )));
        }
        self.open.lock().expect("session table lock").remove(id);
        self.closed
            .lock()
            .expect("closed lock")
            .insert(id.clone(), data.clone());
        Ok(data)
    }
}
