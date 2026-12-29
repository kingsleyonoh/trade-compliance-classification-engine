use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const DEFAULT_MAX_ATTEMPTS: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxTarget {
    NotificationHub,
    WorkflowEngine,
}

impl OutboxTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotificationHub => "notification_hub",
            Self::WorkflowEngine => "workflow_engine",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "notification_hub" => Some(Self::NotificationHub),
            "workflow_engine" => Some(Self::WorkflowEngine),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub tenant_id: Uuid,
    pub event_type: String,
    pub attempts: u32,
}

impl OutboxEvent {
    pub fn new(tenant_id: Uuid, event_type: impl Into<String>) -> Self {
        Self {
            tenant_id,
            event_type: event_type.into(),
            attempts: 0,
        }
    }

    pub fn mark_attempted(&mut self) {
        self.attempts += 1;
    }
}

#[derive(Debug, Clone)]
pub struct NewOutboxEvent {
    pub tenant_id: Uuid,
    pub target: OutboxTarget,
    pub event_type: String,
    pub aggregate_id: Option<Uuid>,
    pub payload: Value,
    pub max_attempts: i32,
}

impl NewOutboxEvent {
    pub fn notification(
        tenant_id: Uuid,
        event_type: impl Into<String>,
        aggregate_id: Option<Uuid>,
        payload: Value,
    ) -> Self {
        Self {
            tenant_id,
            target: OutboxTarget::NotificationHub,
            event_type: event_type.into(),
            aggregate_id,
            payload,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }

    pub fn workflow(
        tenant_id: Uuid,
        event_type: impl Into<String>,
        aggregate_id: Uuid,
        payload: Value,
    ) -> Self {
        Self {
            tenant_id,
            target: OutboxTarget::WorkflowEngine,
            event_type: event_type.into(),
            aggregate_id: Some(aggregate_id),
            payload,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredOutboxEvent {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub target: OutboxTarget,
    pub event_type: String,
    pub aggregate_id: Option<Uuid>,
    pub payload: Value,
    pub status: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub locked_by: Option<String>,
    pub last_error: Option<String>,
}
