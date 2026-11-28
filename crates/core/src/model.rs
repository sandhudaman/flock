use serde::{Deserialize, Serialize};

pub const MAX_DELETES: usize = 25;
pub const MAX_WRITES_PER_RUN: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    AToB,
    BToA,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Busy,
    Free,
    Tentative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recurrence {
    pub freq: Freq,
    pub interval: u32,
    pub days_of_week: Vec<u8>,
    pub until: Option<String>,
    pub count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSnapshot {
    pub id: String,
    pub external_uid: Option<String>,
    pub calendar_id: String,
    pub title: String,
    pub start_rfc3339: String,
    pub end_rfc3339: String,
    pub all_day: bool,
    pub time_zone: String,
    pub location: String,
    pub notes: String,
    pub url: Option<String>,
    pub availability: Availability,
    pub recurrence: Option<Recurrence>,
    pub last_modified_rfc3339: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFlow {
    pub id: String,
    pub name: String,
    pub calendar_a: String,
    pub calendar_b: String,
    pub direction: Direction,
    pub busy_only: bool,
    pub propagate_deletes: bool,
    pub ignore_all_day: bool,
    pub interval_minutes: u32,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub flow_id: String,
    pub event_a: Option<String>,
    pub event_b: Option<String>,
    pub hash_a: String,
    pub hash_b: String,
    pub tombstone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritePayload {
    pub title: String,
    pub start_rfc3339: String,
    pub end_rfc3339: String,
    pub all_day: bool,
    pub time_zone: String,
    pub location: String,
    pub notes: String,
    pub url: Option<String>,
    pub availability: Availability,
    pub recurrence: Option<Recurrence>,
    pub external_uid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    Create {
        calendar_id: String,
        source_event_id: String,
        payload: WritePayload,
    },
    Update {
        calendar_id: String,
        event_id: String,
        source_event_id: String,
        payload: WritePayload,
    },
    Delete {
        calendar_id: String,
        event_id: String,
        title: String,
        start_rfc3339: String,
    },
}

pub fn would_delete_count(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter(|action| matches!(action, Action::Delete { .. }))
        .count()
}
