use super::{ApplyOutcome, Discover, FetchPage, RemoteCalendar};
use flock_core::{Action, Availability, EventSnapshot, Freq, Recurrence, WritePayload};
use serde_json::{json, Value};
use worker::Result;

const AUTH_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const SCOPE: &str = "offline_access Calendars.ReadWrite User.Read";

pub fn authorize_url(client_id: &str, redirect_uri: &str, state: &str) -> String {
    let q = form(&[
        ("response_type", "code"),
        ("response_mode", "query"),
        ("scope", SCOPE),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("state", state),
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
        ("scope", SCOPE),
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
    let mut url = "https://graph.microsoft.com/v1.0/me/calendars?$top=100".to_string();
    let mut calendars = Vec::new();
    for _ in 0..10 {
        let (status, text) = authed(worker::Method::Get, &url, &token, None).await?;
        ensure_2xx(status, &text)?;
        let page: Value = serde_json::from_str(&text)?;
        if let Some(items) = page.get("value").and_then(|v| v.as_array()) {
            for item in items {
                let Some(id) = json_str(item, "id").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let writable = item
                    .get("canEdit")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                calendars.push(RemoteCalendar {
                    remote_id: id.to_string(),
                    title: json_str(item, "name").unwrap_or("").to_string(),
                    writable,
                    extra_json: "{}".to_string(),
                });
            }
        }
        match json_str(&page, "@odata.nextLink").filter(|s| !s.is_empty()) {
            Some(next) => {
                require_https(next)?;
                url = next.to_string();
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
    let url = delta_url(calendar_remote_id, cursor)?;
    let (status, text) = authed(worker::Method::Get, &url, &token, None).await?;
    ensure_2xx(status, &text)?;
    let page: Value = serde_json::from_str(&text)?;
    let mut events = Vec::new();
    let mut deleted_ids = Vec::new();
    absorb(&page, calendar_remote_id, &mut events, &mut deleted_ids);
    let next = if let Some(link) = json_str(&page, "@odata.nextLink").filter(|s| !s.is_empty()) {
        require_https(link)?;
        let (status2, text2) = authed(worker::Method::Get, link, &token, None).await?;
        ensure_2xx(status2, &text2)?;
        let page2: Value = serde_json::from_str(&text2)?;
        absorb(&page2, calendar_remote_id, &mut events, &mut deleted_ids);
        graph_cursor(&page2)
    } else {
        graph_cursor(&page)
    };
    Ok(FetchPage {
        events,
        deleted_ids,
        next_cursor: next,
        secret_update,
    })
}

pub async fn apply(
    secret: &Value,
    calendar_remote_id: &str,
    action: &Action,
) -> Result<ApplyOutcome> {
    let (token, secret_update) = fresh(secret).await?;
    let new_event_id = match action {
        Action::Create { payload, .. } => {
            let url = format!(
                "https://graph.microsoft.com/v1.0/me/calendars/{}/events",
                percent_encode(calendar_remote_id)
            );
            let raw = serde_json::to_string(&event_body(payload))?;
            let (status, text) = authed(worker::Method::Post, &url, &token, Some(&raw)).await?;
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
                "https://graph.microsoft.com/v1.0/me/events/{}",
                percent_encode(event_id)
            );
            let raw = serde_json::to_string(&event_body(payload))?;
            let (status, text) = authed(worker::Method::Patch, &url, &token, Some(&raw)).await?;
            ensure_2xx(status, &text)?;
            None
        }
        Action::Delete { event_id, .. } => {
            let url = format!(
                "https://graph.microsoft.com/v1.0/me/events/{}",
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

fn delta_url(calendar_remote_id: &str, cursor: Option<&str>) -> Result<String> {
    match cursor.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(format!(
            "https://graph.microsoft.com/v1.0/me/calendars/{}/events/delta?$top=50",
            percent_encode(calendar_remote_id)
        )),
        Some(url) => {
            require_https(url)?;
            Ok(url.to_string())
        }
    }
}

fn graph_cursor(page: &Value) -> Option<String> {
    for key in ["@odata.nextLink", "@odata.deltaLink"] {
        if let Some(link) = json_str(page, key).filter(|s| !s.is_empty()) {
            return Some(link.to_string());
        }
    }
    None
}

fn absorb(page: &Value, calendar_id: &str, events: &mut Vec<EventSnapshot>, deleted: &mut Vec<String>) {
    let Some(items) = page.get("value").and_then(|v| v.as_array()) else {
        return;
    };
    for item in items {
        let Some(id) = json_str(item, "id").filter(|s| !s.is_empty()) else {
            continue;
        };
        if item.get("@removed").is_some() {
            deleted.push(id.to_string());
            continue;
        }
        if json_str(item, "type").is_some_and(|s| s.eq_ignore_ascii_case("occurrence")) {
            continue;
        }
        let start = item.get("start").cloned().unwrap_or(Value::Null);
        let end = item.get("end").cloned().unwrap_or(Value::Null);
        events.push(EventSnapshot {
            id: id.to_string(),
            external_uid: json_str(item, "iCalUId")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            calendar_id: calendar_id.to_string(),
            title: json_str(item, "subject").unwrap_or("").to_string(),
            start_rfc3339: json_str(&start, "dateTime").unwrap_or("").to_string(),
            end_rfc3339: json_str(&end, "dateTime").unwrap_or("").to_string(),
            all_day: item.get("isAllDay").and_then(|v| v.as_bool()).unwrap_or(false),
            time_zone: json_str(&start, "timeZone")
                .or_else(|| json_str(&end, "timeZone"))
                .unwrap_or("")
                .to_string(),
            location: item
                .get("location")
                .and_then(|l| json_str(l, "displayName"))
                .unwrap_or("")
                .to_string(),
            notes: notes_of(item),
            url: json_str(item, "webLink")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            availability: match json_str(item, "showAs")
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "free" => Availability::Free,
                "tentative" => Availability::Tentative,
                _ => Availability::Busy,
            },
            recurrence: graph_recurrence(item),
            last_modified_rfc3339: json_str(item, "lastModifiedDateTime")
                .unwrap_or("")
                .to_string(),
        });
    }
}

fn notes_of(item: &Value) -> String {
    let preview = json_str(item, "bodyPreview").unwrap_or("");
    let notes = if !preview.is_empty() {
        preview
    } else {
        item.get("body")
            .and_then(|b| json_str(b, "content"))
            .unwrap_or("")
    };
    truncate_chars(notes, 4000)
}

fn graph_recurrence(item: &Value) -> Option<Recurrence> {
    let rec = item.get("recurrence")?;
    let pattern = rec.get("pattern")?;
    let freq = match json_str(pattern, "type")? {
        "daily" => Freq::Daily,
        "weekly" => Freq::Weekly,
        "absoluteMonthly" | "relativeMonthly" => Freq::Monthly,
        "absoluteYearly" | "relativeYearly" => Freq::Yearly,
        _ => return None,
    };
    let interval = pattern
        .get("interval")
        .and_then(value_i64)
        .unwrap_or(1)
        .max(1) as u32;
    let mut days_of_week = Vec::new();
    if let Some(days) = pattern.get("daysOfWeek").and_then(|v| v.as_array()) {
        for day in days {
            if let Some(name) = day.as_str() {
                if let Some(idx) = weekday_name(name) {
                    days_of_week.push(idx);
                }
            }
        }
    }
    let mut until = None;
    let mut count = None;
    if let Some(range) = rec.get("range") {
        match json_str(range, "type").unwrap_or("") {
            "numbered" => {
                count = range
                    .get("numberOfOccurrences")
                    .and_then(value_i64)
                    .filter(|n| *n > 0)
                    .map(|n| n as u32);
            }
            "endDate" => {
                until = json_str(range, "endDate")
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
            }
            _ => {}
        }
    }
    Some(Recurrence {
        freq,
        interval,
        days_of_week,
        until,
        count,
    })
}

fn event_body(payload: &WritePayload) -> Value {
    let tz = if payload.time_zone.is_empty() {
        "UTC"
    } else {
        payload.time_zone.as_str()
    };
    let mut body = json!({
        "subject": payload.title,
        "body": { "contentType": "text", "content": payload.notes },
        "start": {
            "dateTime": graph_date_time(&payload.start_rfc3339, payload.all_day),
            "timeZone": tz,
        },
        "end": {
            "dateTime": graph_date_time(&payload.end_rfc3339, payload.all_day),
            "timeZone": tz,
        },
        "location": { "displayName": payload.location },
        "isAllDay": payload.all_day,
        "showAs": match payload.availability {
            Availability::Free => "free",
            Availability::Tentative => "tentative",
            Availability::Busy => "busy",
        },
    });
    if let Some(rec) = &payload.recurrence {
        body["recurrence"] = recurrence_body(rec, &payload.start_rfc3339);
    }
    body
}

fn recurrence_body(rec: &Recurrence, start: &str) -> Value {
    let typ = match rec.freq {
        Freq::Daily => "daily",
        Freq::Weekly => "weekly",
        Freq::Monthly => "absoluteMonthly",
        Freq::Yearly => "absoluteYearly",
    };
    let names = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let days: Vec<&str> = rec
        .days_of_week
        .iter()
        .filter_map(|d| names.get(*d as usize).copied())
        .collect();
    let mut pattern = json!({
        "type": typ,
        "interval": rec.interval.max(1),
    });
    if !days.is_empty() {
        pattern["daysOfWeek"] = json!(days);
    }
    if let Some((_, month, day)) = ymd(start) {
        if matches!(rec.freq, Freq::Monthly | Freq::Yearly) {
            pattern["dayOfMonth"] = json!(day);
        }
        if rec.freq == Freq::Yearly {
            pattern["month"] = json!(month);
        }
    }
    let start_date = date_part(start);
    let range = if let Some(count) = rec.count {
        json!({
            "type": "numbered",
            "startDate": start_date,
            "numberOfOccurrences": count,
        })
    } else if let Some(until) = &rec.until {
        json!({
            "type": "endDate",
            "startDate": start_date,
            "endDate": date_part(until),
        })
    } else {
        json!({
            "type": "noEnd",
            "startDate": start_date,
        })
    };
    json!({ "pattern": pattern, "range": range })
}

fn graph_date_time(value: &str, all_day: bool) -> String {
    if all_day {
        return format!("{}T00:00:00", date_part(value));
    }
    let v = value.trim();
    if let Some(stripped) = v.strip_suffix('Z').or_else(|| v.strip_suffix('z')) {
        return stripped.to_string();
    }
    if v.len() > 6 {
        let tail = &v[v.len() - 6..];
        let mark = tail.as_bytes()[0];
        if (mark == b'+' || mark == b'-') && tail.as_bytes().get(3) == Some(&b':') {
            return v[..v.len() - 6].to_string();
        }
    }
    v.to_string()
}

fn weekday_name(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        "monday" => Some(0),
        "tuesday" => Some(1),
        "wednesday" => Some(2),
        "thursday" => Some(3),
        "friday" => Some(4),
        "saturday" => Some(5),
        "sunday" => Some(6),
        _ => None,
    }
}

fn ymd(value: &str) -> Option<(i32, u32, u32)> {
    let d = date_part(value);
    if d.len() < 10 || d.as_bytes().get(4) != Some(&b'-') || d.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    Some((
        d[0..4].parse().ok()?,
        d[5..7].parse().ok()?,
        d[8..10].parse().ok()?,
    ))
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

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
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
    let access_token = require_str(secret, "access_token")?;
    let refresh_token = json_str(secret, "refresh_token").unwrap_or("").to_string();
    let expires_at = secret
        .get("expires_at_unix")
        .and_then(value_i64)
        .unwrap_or(0);
    let client_id = require_str(secret, "client_id")?;
    let client_secret = require_str(secret, "client_secret")?;
    if expires_at > now_unix().saturating_add(60) {
        return Ok((access_token, None));
    }
    if refresh_token.is_empty() {
        return Err(worker::Error::RustError("missing refresh_token".into()));
    }
    let form_body = form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &refresh_token),
        ("client_id", &client_id),
        ("client_secret", &client_secret),
        ("scope", SCOPE),
    ]);
    let (status, text) = post_form(TOKEN_URL, &form_body).await?;
    ensure_2xx(status, &text)?;
    let json = parse_token_json(&text)?;
    let access = json_str(&json, "access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| worker::Error::RustError("token response missing access_token".into()))?;
    let refresh = json_str(&json, "refresh_token")
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token.as_str());
    let expires_in = json.get("expires_in").and_then(value_i64).unwrap_or(3600);
    let updated = oauth_json(
        access,
        refresh,
        now_unix().saturating_add(expires_in),
        &client_id,
        &client_secret,
    );
    Ok((access.to_string(), Some(updated)))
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
        .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn parse_token_json(body: &str) -> Result<Value> {
    serde_json::from_str(body)
        .map_err(|_| worker::Error::RustError("invalid json in token response".into()))
}

fn require_https(url: &str) -> Result<()> {
    let parsed = worker::Url::parse(url)?;
    if parsed.scheme() != "https" {
        return Err(worker::Error::RustError(
            "microsoft cursor must be an https link".into(),
        ));
    }
    Ok(())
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
