use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use crate::agents::mcp_client::McpError;
use crate::memory::MemoryError;
use crate::memory::db::DbError;
use crate::memory::skills::SkillError;
use crate::models::ModelError;
use crate::orchestrator::StepError;
use crate::orchestrator::profiler::ProfilerError;
use crate::orchestrator::router::MAX_REQUEST;
use crate::orchestrator::skills::{DraftError, DryRunError};
use crate::perception::RecorderError;
use crate::perception::os_observer::ObserverError;
use crate::perception::stt_whisper::SttError;
use crate::security::permission_gate::GateError;
use crate::security::workspace::WorkspaceError;

/// Reaches the UI as `{ code, message }`. The UI may show the message as it is.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
    #[error(transparent)]
    Profiler(#[from] ProfilerError),
    #[error(transparent)]
    Recorder(#[from] RecorderError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error("a model is already being downloaded")]
    AlreadyDownloading,
    #[error("there is no agent with this name")]
    UnknownAgent,
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error("no agent is ready: open Agents to see what each one needs")]
    NoAgent,
    #[error("add this folder before looking for suggestions")]
    FolderNotAllowed,
    #[error("write a request first")]
    EmptyRequest,
    #[error("the request is too long: the limit is {MAX_REQUEST} characters")]
    RequestTooLong,
    #[error(transparent)]
    Mcp(#[from] McpError),
    #[error(transparent)]
    Skill(#[from] SkillError),
    #[error(transparent)]
    Draft(#[from] DraftError),
    #[error(transparent)]
    DryRun(#[from] DryRunError),
    #[error("describe the task in up to {MAX_REQUEST} characters")]
    NoTask,
    #[error("a skill is already being drafted")]
    AlreadyDrafting,
    #[error(transparent)]
    Observer(#[from] ObserverError),
    #[error("could not open the system settings: {0}")]
    Settings(std::io::Error),
    #[error("a background task stopped unexpectedly")]
    TaskFailed,
}

impl AppError {
    fn code(&self) -> &'static str {
        match self {
            Self::Gate(gate)
            | Self::Mcp(McpError::Gate(gate))
            | Self::Draft(DraftError::Step(StepError::Refused(gate)))
            | Self::Memory(MemoryError::Gate(gate))
            | Self::Recorder(RecorderError::Memory(MemoryError::Gate(gate))) => match gate {
                GateError::Denied => "denied",
                GateError::Expired => "expired",
                GateError::UnknownRequest => "unknown_request",
                GateError::Path { .. } | GateError::ContainsAppData => "invalid_path",
                GateError::Db(_) => "database",
            },
            Self::Db(_) | Self::Memory(MemoryError::Db(_)) => "database",
            Self::Memory(_) => "namespace",
            Self::Workspace(_) => "workspace",
            Self::Profiler(_) | Self::FolderNotAllowed => "invalid_path",
            Self::NoAgent | Self::UnknownAgent => "agent",
            Self::Recorder(RecorderError::Speech(SttError::Cancelled))
            | Self::Model(ModelError::Cancelled) => "cancelled",
            Self::Recorder(RecorderError::Speech(SttError::NoSpeech)) => "no_speech",
            Self::Recorder(_) => "recorder",
            Self::Model(_) | Self::AlreadyDownloading => "model",
            Self::Draft(DraftError::Step(StepError::Cancelled)) => "cancelled",
            Self::Mcp(_) => "tool_server",
            Self::Skill(_) | Self::Draft(_) | Self::DryRun(_) | Self::AlreadyDrafting => "skill",
            Self::Observer(ObserverError::NotPermitted) => "not_permitted",
            Self::Observer(_) => "observer",
            Self::Settings(_) => "settings",
            Self::EmptyRequest | Self::RequestTooLong | Self::NoTask => "invalid_input",
            Self::TaskFailed => "internal",
        }
    }
}

impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("AppError", 2)?;
        state.serialize_field("code", self.code())?;
        state.serialize_field("message", &self.to_string())?;
        state.end()
    }
}
