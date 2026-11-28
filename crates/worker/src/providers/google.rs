use super::{ApplyOutcome, Discover, FetchPage, RemoteCalendar};
use flock_core::{Action, Availability, EventSnapshot, Freq, Recurrence, WritePayload};
use serde_json::{json, Value};
use worker::Result;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CALENDAR_SCOPE: &str = "https://www.googleapis.com/auth/calendar";

struct Oauth {
    access_token: String,
    refresh_token: String,
    expires_at_unix: i64,
    client_id: String,
    client_secret: String,
}

pub fn authorize_url(client_id: &str, redirect_uri: &str, state: &str) -> String {
    let q = form(&[
        ("response_type", "code"),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("scope", CALENDAR_SCOPE),
        ("state", state),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
    ]);
    format!("{AUTH_URL}?{q}")
}

pub async fn exchange_code(
    client_id: &str,
    client_secret: &str,
    redirect_uri: &str,
    code: &str,
) -> Result<Value> {
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("client_secret", client_secret),
    ]);
    let (status, text) = post_form(TOKEN_URL, &body).await?;
    ensure_2xx(status, &text)?;
    let json = parse_token_json(&text)?;
    let access = json_str(&json, "access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| worker::Error::RustError("token response missing access_token".into()))?;
    let refresh = json_str(&json, "refresh_token").unwrap_or("");
    let expires_in = json.get("expires_in").and_then(value_i64).unwrap_or(3600);
    Ok(oauth_json(
        access,
        refresh,
        now_unix().saturating_add(expires_in),
        client_id,
        client_secret,
    ))
}

pub async fn discover(secret: &Value) -> Result<Discover> {
    let (token, secret_update) = fresh(secret).await?;
    let mut url =
        "https://www.googleapis.com/calendar/v3/users/me/calendarList?maxResults=250".to_string();
    let mut calendars = Vec::new();
    for _ in 0..10 {
        let (status, text) = authed(worker::Method::Get, &url, &token, None).await?;
        ensure_2xx(status, &text)?;
        let page: Value = serde_json::from_str(&text)?;
        if let Some(items) = page.get("items").and_then(|v| v.as_array()) {
            for item in items {
                let Some(id) = json_str(item, "id").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let role = json_str(item, "accessRole").unwrap_or("");
                calendars.push(RemoteCalendar {
                    remote_id: id.to_string(),
                    title: json_str(item, "summary").unwrap_or("").to_string(),
                    writable: role.eq_ignore_ascii_case("owner")
                        || role.eq_ignore_ascii_case("writer"),
                    extra_json: "{}".to_string(),
                });
            }
        }
        match json_str(&page, "nextPageToken").filter(|s| !s.is_empty()) {
            Some(tok) => {
                url = format!(
                    "https://www.googleapis.com/calendar/v3/users/me/calendarList?maxResults=250&pageToken={}",
                    percent_encode(tok)
                );
            }
            None => break,
        }
    }
    Ok((calendars, secret_update))
}

pub async fn fetch_page(
    secret: &Value,
    calendar_remote_id: &str,
    cursor: Option<&str>,
) -> Result<FetchPage> {
    let (token, secret_update) = fresh(secret).await?;
    let (status, text, used_sync) = list_events(&token, calendar_remote_id, cursor).await?;
    let (status, text) = if status == 410 && used_sync {
        let (status, text, _) = list_events(&token, calendar_remote_id, None).await?;
        (status, text)
    } else {
        (status, text)
    };
    ensure_2xx(status, &text)?;
    let page: Value = serde_json::from_str(&text)?;
    let (events, deleted_ids) = map_events(&page, calendar_remote_id);
    Ok(FetchPage {
        events,
        deleted_ids,
        next_cursor: next_cursor(&page),
        secret_update,
    })
}

pub async fn apply(
    secret: &Value,
    calendar_remote_id: &str,
    action: &Action,
) -> Result<ApplyOutcome> {
    let (token, secret_update) = fresh(secret).await?;
    let cal = percent_encode(calendar_remote_id);
    let new_event_id = match action {
        Action::Create { payload, .. } => {
            let url = format!("https://www.googleapis.com/calendar/v3/calendars/{cal}/events");
            let raw = serde_json::to_string(&event_body(payload))?;
            let (status, text) =
                authed(worker::Method::Post, &url, &token, Some(&raw)).await?;
            ensure_2xx(status, &text)?;
            let created: Value = serde_json::from_str(&text)?;
            let id = json_str(&created, "id").filter(|s| !s.is_empty()).ok_or_else(|| {
                worker::Error::RustError("create response missing id".into())
            })?;
            Some(id.to_string())
        }
        Action::Update {
            event_id, payload, ..
        } => {
            let url = format!(
                "https://www.googleapis.com/calendar/v3/calendars/{cal}/events/{}",
                percent_encode(event_id)
            );
            let raw = serde_json::to_string(&event_body(payload))?;
            let (status, text) =
                authed(worker::Method::Patch, &url, &token, Some(&raw)).await?;
            ensure_2xx(status, &text)?;
            None
        }
        Action::Delete { event_id, .. } => {
            let url = format!(
                "https://www.googleapis.com/calendar/v3/calendars/{cal}/events/{}",
                percent_encode(event_id)
            );
            let (status, text) = authed(worker::Method::Delete, &url, &token, None).await?;
            ensure_2xx(status, &text)?;
            None
        }
    };
    Ok(ApplyOutcome {
        new_event_id,
        secret_update,
    })
}

enum Listed {
    None,
    Sync(String),
    Page(String),
}

fn classify(cursor: Option<&str>) -> Listed {
    let Some(cursor) = cursor.map(str::trim).filter(|s| !s.is_empty()) else {
        return Listed::None;
    };
    if let Some(rest) = cursor.strip_prefix("sync:") {
        if rest.is_empty() {
            Listed::None
        } else {
            Listed::Sync(rest.to_string())
        }
    } else if let Some(rest) = cursor.strip_prefix("page:") {
        if rest.is_empty() {
            Listed::None
        } else {
            Listed::Page(rest.to_string())
        }
    } else {
        Listed::Sync(cursor.to_string())
    }
}

async fn list_events(
    token: &str,
    calendar_id: &str,
    cursor: Option<&str>,
) -> Result<(u16, String, bool)> {
    let mut pairs = vec![
        ("maxResults".to_string(), "50".to_string()),
        ("singleEvents".to_string(), "false".to_string()),
    ];
    let mut used_sync = false;
    match classify(cursor) {
        Listed::Sync(sync) => {
            pairs.push(("syncToken".to_string(), sync));
            used_sync = true;
        }
        Listed::Page(page) => pairs.push(("pageToken".to_string(), page)),
        Listed::None => {}
    }
    let qs = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!(
        "https://www.googleapis.com/calendar/v3/calendars/{}/events?{qs}",
        percent_encode(calendar_id)
    );
    let (status, text) = authed(worker::Method::Get, &url, token, None).await?;
    Ok((status, text, used_sync))
}

fn next_cursor(page: &Value) -> Option<String> {
    if let Some(tok) = json_str(page, "nextPageToken").filter(|s| !s.is_empty()) {
        return Some(format!("page:{tok}"));
    }
    json_str(page, "nextSyncToken")
        .filter(|s| !s.is_empty())
        .map(|tok| format!("sync:{tok}"))
}

fn map_events(page: &Value, calendar_id: &str) -> (Vec<EventSnapshot>, Vec<String>) {
    let mut events = Vec::new();
    let mut deleted_ids = Vec::new();
    let Some(items) = page.get("items").and_then(|v| v.as_array()) else {
        return (events, deleted_ids);
    };
    for item in items {
        let Some(id) = json_str(item, "id").filter(|s| !s.is_empty()) else {
            continue;
        };
        if json_str(item, "recurringEventId").is_some_and(|s| !s.is_empty()) {
            continue;
        }
        if json_str(item, "status").is_some_and(|s| s.eq_ignore_ascii_case("cancelled")) {
            deleted_ids.push(id.to_string());
            continue;
        }
        let start = item.get("start").cloned().unwrap_or(Value::Null);
        let end = item.get("end").cloned().unwrap_or(Value::Null);
        let (start_rfc3339, all_day) = endpoint(&start);
        let (end_rfc3339, _) = endpoint(&end);
        events.push(EventSnapshot {
            id: id.to_string(),
            external_uid: json_str(item, "iCalUID")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            calendar_id: calendar_id.to_string(),
            title: json_str(item, "summary").unwrap_or("").to_string(),
            start_rfc3339,
            end_rfc3339,
            all_day,
            time_zone: json_str(&start, "timeZone")
                .or_else(|| json_str(&end, "timeZone"))
                .unwrap_or("")
                .to_string(),
            location: json_str(item, "location").unwrap_or("").to_string(),
            notes: json_str(item, "description").unwrap_or("").to_string(),
            url: json_str(item, "htmlLink")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            availability: if json_str(item, "transparency")
                .is_some_and(|s| s.eq_ignore_ascii_case("transparent"))
            {
                Availability::Free
            } else {
                Availability::Busy
            },
            recurrence: parse_rrule(item),
            last_modified_rfc3339: json_str(item, "updated").unwrap_or("").to_string(),
        });
    }
    (events, deleted_ids)
}

fn endpoint(point: &Value) -> (String, bool) {
    if let Some(dt) = json_str(point, "dateTime").filter(|s| !s.is_empty()) {
        (dt.to_string(), false)
    } else if let Some(date) = json_str(point, "date").filter(|s| !s.is_empty()) {
        (date.to_string(), true)
    } else {
        (String::new(), false)
    }
}

fn parse_rrule(item: &Value) -> Option<Recurrence> {
    let lines = item.get("recurrence")?.as_array()?;
    let raw = lines.iter().find_map(|v| {
        let line = v.as_str()?;
        let (head, body) = line.split_once(':')?;
        if head.split(';').next()?.eq_ignore_ascii_case("RRULE") {
            Some(body)
        } else {
            None
        }
    })?;
    let mut freq = None;
    let mut interval = 1u32;
    let mut days_of_week = Vec::new();
    let mut until = None;
    let mut count = None;
    for part in raw.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim().to_ascii_uppercase().as_str() {
            "FREQ" => {
                freq = match v.trim().to_ascii_uppercase().as_str() {
                    "DAILY" => Some(Freq::Daily),
                    "WEEKLY" => Some(Freq::Weekly),
                    "MONTHLY" => Some(Freq::Monthly),
                    "YEARLY" => Some(Freq::Yearly),
                    _ => None,
                };
            }
            "INTERVAL" => interval = v.trim().parse::<u32>().unwrap_or(1).max(1),
            "BYDAY" => {
                for tok in v.split(',') {
                    if let Some(day) = day_index(tok.trim()) {
                        days_of_week.push(day);
                    }
                }
            }
            "COUNT" => count = v.trim().parse().ok(),
            "UNTIL" => {
                let u = v.trim();
                if !u.is_empty() {
                    until = Some(u.to_string());
                }
            }
            _ => {}
        }
    }
    Some(Recurrence {
        freq: freq?,
        interval,
        days_of_week,
        until,
        count,
    })
}

fn day_index(tok: &str) -> Option<u8> {
    let letters: String = tok.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    match letters.to_ascii_uppercase().as_str() {
        "MO" => Some(0),
        "TU" => Some(1),
        "WE" => Some(2),
        "TH" => Some(3),
        "FR" => Some(4),
        "SA" => Some(5),
        "SU" => Some(6),
        _ => None,
    }
}

fn event_body(payload: &WritePayload) -> Value {
    let mut body = json!({
        "summary": payload.title,
        "location": payload.location,
        "description": payload.notes,
        "start": when(&payload.start_rfc3339, payload.all_day, &payload.time_zone),
        "end": when(&payload.end_rfc3339, payload.all_day, &payload.time_zone),
        "transparency": match payload.availability {
            Availability::Free => "transparent",
            Availability::Busy | Availability::Tentative => "opaque",
        },
    });
    if let Some(rec) = &payload.recurrence {
        body["recurrence"] = json!([rrule_from(rec)]);
    }
    body
}

fn when(value: &str, all_day: bool, tz: &str) -> Value {
    if all_day {
        json!({ "date": date_part(value) })
    } else {
        json!({
            "dateTime": value,
            "timeZone": if tz.is_empty() { "UTC" } else { tz },
        })
    }
}

fn rrule_from(rec: &Recurrence) -> String {
    let freq = match rec.freq {
        Freq::Daily => "DAILY",
        Freq::Weekly => "WEEKLY",
        Freq::Monthly => "MONTHLY",
        Freq::Yearly => "YEARLY",
    };
    let mut s = format!("RRULE:FREQ={freq};INTERVAL={}", rec.interval.max(1));
    if !rec.days_of_week.is_empty() {
        let names = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
        let days: Vec<&str> = rec
            .days_of_week
            .iter()
            .filter_map(|d| names.get(*d as usize).copied())
            .collect();
        if !days.is_empty() {
            s.push_str(";BYDAY=");
            s.push_str(&days.join(","));
        }
    }
    if let Some(count) = rec.count {
        s.push_str(&format!(";COUNT={count}"));
    }
    if let Some(until) = &rec.until {
        if !until.is_empty() {
            s.push_str(";UNTIL=");
            s.push_str(&google_until(until));
        }
    }
    s
}

fn google_until(until: &str) -> String {
    let u = until.trim();
    if u.len() >= 8 && u.as_bytes()[..8].iter().all(|b| b.is_ascii_digit()) && !u.contains('-') {
        return u.to_string();
    }
    let d = date_part(u);
    if d.len() == 10 && d.as_bytes().get(4) == Some(&b'-') {
        return format!("{}T000000Z", d.replace('-', ""));
    }
    u.to_string()
}

fn date_part(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 10 && s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(7) == Some(&b'-') {
        return s[..10].to_string();
    }
    if s.len() >= 8 && s.as_bytes()[..8].iter().all(|b| b.is_ascii_digit()) {
        return format!("{}-{}-{}", &s[0..4], &s[4..6], &s[6..8]);
    }
    s.to_string()
}

fn oauth_from(secret: &Value) -> Result<Oauth> {
    Ok(Oauth {
        access_token: require_str(secret, "access_token")?,
        refresh_token: json_str(secret, "refresh_token").unwrap_or("").to_string(),
        expires_at_unix: secret.get("expires_at_unix").and_then(value_i64).unwrap_or(0),
        client_id: require_str(secret, "client_id")?,
        client_secret: require_str(secret, "client_secret")?,
    })
}

fn oauth_json(
    access_token: &str,
    refresh_token: &str,
    expires_at_unix: i64,
    client_id: &str,
    client_secret: &str,
) -> Value {
    json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_at_unix": expires_at_unix,
        "client_id": client_id,
        "client_secret": client_secret,
    })
}

async fn fresh(secret: &Value) -> Result<(String, Option<Value>)> {
    let current = oauth_from(secret)?;
    if current.expires_at_unix > now_unix().saturating_add(60) {
        return Ok((current.access_token, None));
    }
    if current.refresh_token.is_empty() {
        return Err(worker::Error::RustError("missing refresh_token".into()));
    }
    let form_body = form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &current.refresh_token),
        ("client_id", &current.client_id),
        ("client_secret", &current.client_secret),
    ]);
    let (status, text) = post_form(TOKEN_URL, &form_body).await?;
    ensure_2xx(status, &text)?;
    let json = parse_token_json(&text)?;
    let access = json_str(&json, "access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| worker::Error::RustError("token response missing access_token".into()))?;
    let refresh = json_str(&json, "refresh_token")
        .filter(|s| !s.is_empty())
        .unwrap_or(&current.refresh_token);
    let expires_in = json.get("expires_in").and_then(value_i64).unwrap_or(3600);
    let updated = oauth_json(
        access,
        refresh,
        now_unix().saturating_add(expires_in),
        &current.client_id,
        &current.client_secret,
    );
    let token = access.to_string();
    Ok((token, Some(updated)))
}

fn require_str(v: &Value, key: &str) -> Result<String> {
    json_str(v, key)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| worker::Error::RustError(format!("secret missing {key}")))
}

fn json_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn value_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| {
            v.as_f64()
                .filter(|n| n.is_finite())
                .map(|n| n as i64)
        })
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn parse_token_json(body: &str) -> Result<Value> {
    serde_json::from_str(body)
        .map_err(|_| worker::Error::RustError("invalid json in token response".into()))
}

async fn authed(
    method: worker::Method,
    url: &str,
    token: &str,
    body: Option<&str>,
) -> Result<(u16, String)> {
    let headers = worker::Headers::new();
    headers.set("Authorization", &format!("Bearer {token}"))?;
    headers.set("Accept", "application/json")?;
    if body.is_some() {
        headers.set("Content-Type", "application/json")?;
    }
    http(method, url, headers, body).await
}

async fn post_form(url: &str, form_body: &str) -> Result<(u16, String)> {
    let headers = worker::Headers::new();
    headers.set("Content-Type", "application/x-www-form-urlencoded")?;
    headers.set("Accept", "application/json")?;
    http(worker::Method::Post, url, headers, Some(form_body)).await
}

async fn http(
    method: worker::Method,
    url: &str,
    headers: worker::Headers,
    body: Option<&str>,
) -> Result<(u16, String)> {
    let mut init = worker::RequestInit::new();
    init.with_method(method).with_headers(headers);
    if let Some(body) = body {
        init.with_body(Some(worker::wasm_bindgen::JsValue::from_str(body)));
    }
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
        Err(http_error(status, body))
    }
}

fn http_error(status: u16, body: &str) -> worker::Error {
    let snippet: String = body.chars().take(180).collect();
    let snippet = snippet.replace(['\n', '\r'], " ");
    worker::Error::RustError(format!("http {status}: {snippet}"))
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

fn now_unix() -> i64 {
    (worker::Date::now().as_millis() / 1000) as i64
}
