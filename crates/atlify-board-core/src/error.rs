use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("quorum unavailable: {0}")]
    QuorumUnavailable(String),
    #[error("storage error: {0}")]
    Storage(#[from] atlify_board_storage::StorageError),
    #[error("identity error: {0}")]
    Identity(#[from] atlify_board_identity::IdentityError),
    #[error("protocol error: {0}")]
    Protocol(#[from] atlify_board_protocol::EventError),
    #[error("network error: {0}")]
    Network(#[from] atlify_board_network::NetworkError),
    #[error("sync error: {0}")]
    Sync(#[from] atlify_board_sync::SyncError),
    #[error("quorum error: {0}")]
    Quorum(#[from] atlify_board_sync::QuorumError),
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<anyhow::Error> for CoreError {
    fn from(err: anyhow::Error) -> Self {
        CoreError::Internal(err.to_string())
    }
}

impl CoreError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            CoreError::NotFound(_)
            | CoreError::Storage(atlify_board_storage::StorageError::NotFound(_)) => {
                StatusCode::NOT_FOUND
            }
            CoreError::Forbidden(_) => StatusCode::FORBIDDEN,
            CoreError::Conflict(_)
            | CoreError::Storage(atlify_board_storage::StorageError::Conflict(_)) => {
                StatusCode::CONFLICT
            }
            CoreError::BadRequest(_)
            | CoreError::Storage(atlify_board_storage::StorageError::BadRequest(_))
            | CoreError::Protocol(_) => StatusCode::BAD_REQUEST,
            CoreError::QuorumUnavailable(_)
            | CoreError::Quorum(atlify_board_sync::QuorumError::QuorumUnavailable { .. }) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            CoreError::Quorum(
                atlify_board_sync::QuorumError::TaskClaimed { .. }
                | atlify_board_sync::QuorumError::ClaimLost { .. }
                | atlify_board_sync::QuorumError::Preempted { .. },
            ) => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            CoreError::NotFound(_)
            | CoreError::Storage(atlify_board_storage::StorageError::NotFound(_)) => "not_found",
            CoreError::Forbidden(_) => "forbidden",
            CoreError::Conflict(_)
            | CoreError::Storage(atlify_board_storage::StorageError::Conflict(_))
            | CoreError::Quorum(
                atlify_board_sync::QuorumError::TaskClaimed { .. }
                | atlify_board_sync::QuorumError::ClaimLost { .. }
                | atlify_board_sync::QuorumError::Preempted { .. },
            ) => "conflict",
            CoreError::BadRequest(_)
            | CoreError::Storage(atlify_board_storage::StorageError::BadRequest(_))
            | CoreError::Protocol(_) => "bad_request",
            CoreError::QuorumUnavailable(_)
            | CoreError::Quorum(atlify_board_sync::QuorumError::QuorumUnavailable { .. }) => {
                "quorum_unavailable"
            }
            _ => "internal_error",
        }
    }
}

impl IntoResponse for CoreError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let code = self.code();
        let msg = self.to_string();
        (
            status,
            Json(json!({ "error": { "code": code, "message": msg } })),
        )
            .into_response()
    }
}

pub type CoreResult<T> = Result<T, CoreError>;
