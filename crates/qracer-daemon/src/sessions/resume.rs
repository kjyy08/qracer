use super::*;

impl SessionTable {
    /// Ends the adapter's pause after a person used the target app. The
    /// adapter refuses until a snapshot observed the app after their input;
    /// nothing is sent to the app either way.
    pub async fn resume(&self, params: ResumeParams) -> Result<ResumeReply> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        session.finish_interrupted_action();
        let request = serde_json::to_value(&params).unwrap_or_default();
        let ts_start = now();
        let result = session
            .adapter
            .resume(ResumeRequest {
                session: session.context.clone(),
                state: session.state.clone(),
            })
            .await;
        if result
            .as_ref()
            .is_ok_and(|d| d.as_ref().is_some_and(|d| d["resumed"] == true))
        {
            // Points of screenshots taken before or during the pause are
            // not used after it.
            session.person_used_app();
        }
        let generation = session.observation.generation();
        session.record(
            "resume",
            request,
            ts_start,
            &result,
            StepFields {
                generation: Some(generation),
                detail: result.as_ref().ok().cloned().flatten(),
                ..StepFields::default()
            },
        );
        let detail = result?;
        Ok(ResumeReply {
            session: params.session,
            supported: detail.is_some(),
            resumed: detail.as_ref().is_some_and(|d| d["resumed"] == true),
            paused: detail.as_ref().is_some_and(|d| d["paused"] == true),
            detail: detail.unwrap_or(Value::Null),
            warnings: session.take_warnings(),
        })
    }
}
