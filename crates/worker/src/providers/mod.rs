use flock_core::{Action, EventSnapshot};
use serde_json::Value;
use worker::Result;

mod caldav;
mod google;
mod ics;
mod microsoft;

#[derive(Debug, Clone)]
pub struct RemoteCalendar {
    pub remote_id: String,
    pub title: String,
    pub writable: bool,
    pub extra_json: String,
}

#[derive(Debug, Clone)]
pub struct FetchPage {
    pub events: Vec<EventSnapshot>,
    pub deleted_ids: Vec<String>,
    pub next_cursor: Option<String>,
    pub secret_update: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ApplyOutcome {
    pub new_event_id: Option<String>,
    pub secret_update: Option<Value>,
}

pub type Discover = (Vec<RemoteCalendar>, Option<Value>);

pub fn google_authorize_url(client_id: &str, redirect_uri: &str, state: &str) -> String {
    google::authorize_url(client_id, redirect_uri, state)
}

pub async fn google_exchange_code(
    client_id: &str,
    client_secret: &str,
    redirect_uri: &str,
    code: &str,
) -> Result<Value> {
    google::exchange_code(client_id, client_secret, redirect_uri, code).await
}

pub fn microsoft_authorize_url(client_id: &str, redirect_uri: &str, state: &str) -> String {
    microsoft::authorize_url(client_id, redirect_uri, state)
}

pub async fn microsoft_exchange_code(
    client_id: &str,
    client_secret: &str,
    redirect_uri: &str,
    code: &str,
) -> Result<Value> {
    microsoft::exchange_code(client_id, client_secret, redirect_uri, code).await
}

pub async fn caldav_login(server: &str, username: &str, password: &str) -> Result<Value> {
    caldav::login(server, username, password).await
}

pub async fn discover(provider: &str, secret: &Value) -> Result<Discover> {
    match provider {
        "google" => google::discover(secret).await,
        "microsoft" => microsoft::discover(secret).await,
        "caldav" => caldav::discover(secret).await,
        "ics" => ics::discover(secret).await,
        other => Err(worker::Error::RustError(format!("unknown provider {other}"))),
    }
}

pub async fn fetch_page(
    provider: &str,
    secret: &Value,
    calendar_remote_id: &str,
    cursor: Option<&str>,
) -> Result<FetchPage> {
    match provider {
        "google" => google::fetch_page(secret, calendar_remote_id, cursor).await,
        "microsoft" => microsoft::fetch_page(secret, calendar_remote_id, cursor).await,
        "caldav" => caldav::fetch_page(secret, calendar_remote_id, cursor).await,
        "ics" => ics::fetch_page(secret, calendar_remote_id, cursor).await,
        other => Err(worker::Error::RustError(format!("unknown provider {other}"))),
    }
}

pub async fn apply_action(
    provider: &str,
    secret: &Value,
    calendar_remote_id: &str,
    action: &Action,
) -> Result<ApplyOutcome> {
    match provider {
        "google" => google::apply(secret, calendar_remote_id, action).await,
        "microsoft" => microsoft::apply(secret, calendar_remote_id, action).await,
        "caldav" => caldav::apply(secret, calendar_remote_id, action).await,
        "ics" => ics::apply(secret, calendar_remote_id, action).await,
        other => Err(worker::Error::RustError(format!("unknown provider {other}"))),
    }
}
