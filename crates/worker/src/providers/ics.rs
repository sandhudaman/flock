use super::{ApplyOutcome, Discover, FetchPage, RemoteCalendar};
use flock_core::Action;
use serde_json::Value;
use worker::Result;

pub async fn discover(secret: &Value) -> Result<Discover> {
    let url = https_url(secret)?;
    let (status, body) = get(&url).await?;
    ensure_2xx(status, &body)?;
    let _parsed = flock_core::parse_ics(&body, "ics");
    Ok((
        vec![RemoteCalendar {
            remote_id: url,
            title: "ICS".to_string(),
            writable: false,
            extra_json: "{}".to_string(),
        }],
        None,
    ))
}

pub async fn fetch_page(
    secret: &Value,
    calendar_remote_id: &str,
    cursor: Option<&str>,
) -> Result<FetchPage> {
    let _ = cursor;
    let url = https_url(secret)?;
    let (status, body) = get(&url).await?;
    ensure_2xx(status, &body)?;
    let mut events = flock_core::parse_ics(&body, calendar_remote_id);
    if events.len() > 50 {
        events.truncate(50);
    }
    Ok(FetchPage {
        events,
        deleted_ids: Vec::new(),
        next_cursor: None,
        secret_update: None,
    })
}

pub async fn apply(
    secret: &Value,
    calendar_remote_id: &str,
    action: &Action,
) -> Result<ApplyOutcome> {
    let _ = (secret, calendar_remote_id, action);
    Err(worker::Error::RustError(
        "ics calendars are read-only".into(),
    ))
}

fn https_url(secret: &Value) -> Result<String> {
    let raw = secret
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return Err(worker::Error::RustError("secret missing url".into()));
    }
    let parsed = worker::Url::parse(raw)
        .map_err(|_| worker::Error::RustError("ics url must be https".into()))?;
    if parsed.scheme() != "https" {
        return Err(worker::Error::RustError("ics url must be https".into()));
    }
    Ok(parsed.to_string())
}

async fn get(url: &str) -> Result<(u16, String)> {
    let mut init = worker::RequestInit::new();
    init.with_method(worker::Method::Get);
    let req = worker::Request::new_with_init(url, &init)?;
    let fetch = worker::Fetch::Request(req);
    let mut resp = fetch.send().await?;
    let status = resp.status_code();
    let text = resp.text().await?;
    Ok((status, text))
}

fn ensure_2xx(status: u16, body: &str) -> Result<()> {
    if (200..300).contains(&status) {
        Ok(())
    } else {
        let snippet: String = body.chars().take(180).collect();
        let snippet = snippet.replace(['\n', '\r'], " ");
        Err(worker::Error::RustError(format!("http {status}: {snippet}")))
    }
}
