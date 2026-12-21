use super::session::{call, to_params};
use qracer_core::evidence::{StepRecord, read_steps};
use qracer_core::map::run::SessionPort;
use qracer_core::protocol::*;
use qracer_core::session::SessionId;
use qracer_core::{Error, Result};

pub struct DaemonPort;

#[async_trait::async_trait]
impl SessionPort for DaemonPort {
    async fn snapshot(&self, params: SnapshotParams) -> Result<SnapshotReply> {
        call("snapshot", to_params(&params)).await
    }
    async fn act(&self, params: ActParams) -> Result<ActReply> {
        call("act", to_params(&params)).await
    }
    async fn wait(&self, params: WaitParams) -> Result<WaitReply> {
        call("wait", to_params(&params)).await
    }
    async fn shot(&self, params: ShotParams) -> Result<ShotReply> {
        call("shot", to_params(&params)).await
    }
    async fn records(&self, session: &SessionId) -> Result<Vec<StepRecord>> {
        let status: StatusReply = call("status", serde_json::json!({})).await?;
        let entry = status
            .sessions
            .iter()
            .find(|s| &s.session == session)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::SessionNotFound,
                    format!("session {session} is no longer open"),
                )
            })?;
        read_steps(std::path::Path::new(&entry.evidence_dir))
            .map_err(|e| Error::adapter_failed(e.to_string()))
    }
}
