use super::{ApplyOutcome, Discover, FetchPage, RemoteCalendar};
use base64::Engine;
use flock_core::{Action, WritePayload};
use serde_json::{json, Value};
use worker::Result;

const PRINCIPAL_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:current-user-principal/></d:prop>
</d:propfind>"#;

const HOME_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><c:calendar-home-set/></d:prop>
</d:propfind>"#;

const LIST_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
  </d:prop>
</d:propfind>"#;

pub async fn login(server: &str, username: &str, password: &str) -> Result<Value> {
    let server = require_https(server, "server_url must be https")?;
    let (status, text) = propfind(&server, username, password, "0", PRINCIPAL_BODY).await?;
    ensure_2xx(status, &text)?;
    let principal_inner = first_inner(&text, "current-user-principal").unwrap_or_default();
    let principal_href = href_text(&principal_inner).ok_or_else(|| {
        worker::Error::RustError("current-user-principal not found".into())
    })?;
    let principal_url = join_url(&server, &principal_href)?;
    let (status, text) = propfind(&principal_url, username, password, "0", HOME_BODY).await?;
    ensure_2xx(status, &text)?;
    let mut secret = json!({
        "server_url": server,
        "username": username,
        "password": password,
    });
    if let Some(home_inner) = first_inner(&text, "calendar-home-set") {
        if let Some(href) = href_text(&home_inner) {
            secret["calendar_home"] = json!(join_url(&principal_url, &href)?);
        }
    }
    Ok(secret)
}

pub async fn discover(secret: &Value) -> Result<Discover> {
    let (server, username, password, home) = creds(secret)?;
    let _ = server;
    let (status, text) = propfind(&home, &username, &password, "1", LIST_BODY).await?;
    ensure_2xx(status, &text)?;
    let mut calendars = Vec::new();
    for response in element_inners(&text, "response") {
        let Some(href_raw) = href_text(&response) else {
            continue;
        };
        let href = join_url(&home, &href_raw)?;
        if same_resource(&href, &home) {
            continue;
        }
        let rtype = first_inner(&response, "resourcetype").unwrap_or_default();
        if !has_element(&rtype, "calendar") {
            continue;
        }
        let title = first_inner(&response, "displayname")
            .map(|inner| xml_text(&inner).trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| fallback_title(&href));
        calendars.push(RemoteCalendar {
            remote_id: href,
            title,
            writable: true,
            extra_json: "{}".to_string(),
        });
    }
    Ok((calendars, None))
}

pub async fn fetch_page(
    secret: &Value,
    calendar_remote_id: &str,
    cursor: Option<&str>,
) -> Result<FetchPage> {
    let _ = cursor;
    let (server, username, password, _home) = creds(secret)?;
    let url = resolve_href(&server, calendar_remote_id)?;
    let (start, end) = window();
    let xml = calendar_query(&start, &end);
    let (status, text) = dav(
        worker::Method::Report,
        &url,
        &username,
        &password,
        Some("1"),
        Some(&xml),
        Some("application/xml; charset=utf-8"),
    )
    .await?;
    ensure_2xx(status, &text)?;
    let mut events = Vec::new();
    for data in element_inners(&text, "calendar-data") {
        if events.len() >= 50 {
            break;
        }
        let ics = xml_text(&data);
        let mut parsed = flock_core::parse_ics(&ics, calendar_remote_id);
        let room = 50 - events.len();
        if parsed.len() > room {
            parsed.truncate(room);
        }
        events.extend(parsed);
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
    let (server, username, password, _home) = creds(secret)?;
    match action {
        Action::Create {
            source_event_id,
            payload,
            ..
        } => {
            let uid_src = payload
                .external_uid
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(source_event_id.as_str());
            let uid = sanitize_uid(uid_src);
            let raw = format!("{}/{uid}.ics", calendar_remote_id.trim_end_matches('/'));
            let href = resolve_href(&server, &raw)?;
            put_ics(&href, &username, &password, &uid, payload).await?;
            Ok(ApplyOutcome {
                new_event_id: Some(href),
                secret_update: None,
            })
        }
        Action::Update {
            event_id, payload, ..
        } => {
            let href = event_href(&server, calendar_remote_id, event_id)?;
            let uid = uid_for_update(event_id, payload);
            put_ics(&href, &username, &password, &uid, payload).await?;
            Ok(ApplyOutcome {
                new_event_id: None,
                secret_update: None,
            })
        }
        Action::Delete { event_id, .. } => {
            let href = event_href(&server, calendar_remote_id, event_id)?;
            let (status, text) = dav(
                worker::Method::Delete,
                &href,
                &username,
                &password,
                None,
                None,
                None,
            )
            .await?;
            ensure_2xx(status, &text)?;
            Ok(ApplyOutcome {
                new_event_id: None,
                secret_update: None,
            })
        }
    }
}

async fn put_ics(
    href: &str,
    username: &str,
    password: &str,
    uid: &str,
    payload: &WritePayload,
) -> Result<()> {
    let body = flock_core::event_to_ics(uid, payload);
    let (status, text) = dav(
        worker::Method::Put,
        href,
        username,
        password,
        None,
        Some(&body),
        Some("text/calendar; charset=utf-8"),
    )
    .await?;
    ensure_2xx(status, &text)
}

fn event_href(server: &str, calendar_remote_id: &str, event_id: &str) -> Result<String> {
    if looks_like_url(event_id) {
        return resolve_href(server, event_id);
    }
    let id = event_id.trim_start_matches('/');
    let id = id.strip_suffix(".ics").unwrap_or(id);
    let raw = format!("{}/{id}.ics", calendar_remote_id.trim_end_matches('/'));
    resolve_href(server, &raw)
}

fn uid_for_update(event_id: &str, payload: &WritePayload) -> String {
    if let Some(uid) = payload.external_uid.as_deref().filter(|s| !s.is_empty()) {
        return sanitize_uid(uid);
    }
    let leaf = event_id.rsplit('/').next().unwrap_or(event_id);
    let leaf = leaf.strip_suffix(".ics").unwrap_or(leaf);
    sanitize_uid(leaf)
}

fn sanitize_uid(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars().take(128) {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "event".to_string()
    } else {
        trimmed.to_string()
    }
}

fn looks_like_url(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn creds(secret: &Value) -> Result<(String, String, String, String)> {
    let server = require_https(
        json_str(secret, "server_url").unwrap_or(""),
        "server_url must be https",
    )?;
    let username = require_str(secret, "username")?;
    let password = match secret.get("password").and_then(|v| v.as_str()) {
        Some(password) => password.to_string(),
        None => return Err(worker::Error::RustError("secret missing password".into())),
    };
    let home = require_https(
        json_str(secret, "calendar_home").unwrap_or(""),
        "calendar_home missing",
    )?;
    Ok((server, username, password, home))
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

fn require_https(url: &str, message: &str) -> Result<String> {
    let parsed = worker::Url::parse(url.trim()).map_err(|_| {
        worker::Error::RustError(message.into())
    })?;
    if parsed.scheme() != "https" {
        return Err(worker::Error::RustError(message.into()));
    }
    Ok(parsed.to_string())
}

fn resolve_href(server: &str, href: &str) -> Result<String> {
    let href = href.trim();
    if href.is_empty() {
        return Err(worker::Error::RustError("empty caldav href".into()));
    }
    if looks_like_url(href) {
        return require_https(href, "caldav url must be https");
    }
    join_url(server, href)
}

fn join_url(base: &str, href: &str) -> Result<String> {
    let href = decode_entities(href.trim());
    if href.is_empty() {
        return Err(worker::Error::RustError("empty caldav href".into()));
    }
    let base_url = worker::Url::parse(base.trim())?;
    let joined = base_url.join(&href)?;
    if joined.scheme() != "https" {
        return Err(worker::Error::RustError("caldav url must be https".into()));
    }
    Ok(joined.to_string())
}

fn same_resource(a: &str, b: &str) -> bool {
    if norm(a) == norm(b) {
        return true;
    }
    match (worker::Url::parse(a), worker::Url::parse(b)) {
        (Ok(ua), Ok(ub)) => {
            ua.scheme() == ub.scheme()
                && ua.host_str() == ub.host_str()
                && ua.port_or_known_default() == ub.port_or_known_default()
                && norm(ua.path()) == norm(ub.path())
        }
        _ => false,
    }
}

fn norm(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn fallback_title(href: &str) -> String {
    worker::Url::parse(href)
        .ok()
        .and_then(|u| {
            u.path_segments().and_then(|segs| {
                segs.filter(|s| !s.is_empty()).last().map(|s| s.to_string())
            })
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Calendar".to_string())
}

fn calendar_query(start: &str, end: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">
        <c:time-range start="{start}" end="{end}"/>
      </c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#
    )
}

fn window() -> (String, String) {
    let now = now_unix();
    let start = now.saturating_sub(30 * 86_400);
    let end = now.saturating_add(365 * 86_400);
    (format_caldav(start), format_caldav(end))
}

fn format_caldav(secs: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil_hms(secs);
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

fn civil_hms(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn civil_from_days(z_days: i64) -> (i32, u32, u32) {
    let z = z_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y as i32, m as u32, d as u32)
}

fn now_unix() -> i64 {
    (worker::Date::now().as_millis() / 1000) as i64
}

/// `worker::Method` has `Report` but not `PROPFIND`, so the verb is set on the web_sys request.
async fn propfind(
    url: &str,
    username: &str,
    password: &str,
    depth: &str,
    body: &str,
) -> Result<(u16, String)> {
    let headers = worker::Headers::new();
    headers.set("Authorization", &basic_header(username, password))?;
    headers.set("Depth", depth)?;
    headers.set("Content-Type", "application/xml; charset=utf-8")?;
    let init = worker::web_sys::RequestInit::new();
    init.set_method("PROPFIND");
    init.set_headers(headers.as_ref());
    let body_js = worker::wasm_bindgen::JsValue::from_str(body);
    init.set_body(&body_js);
    let web_req = worker::web_sys::Request::new_with_str_and_init(url, &init).map_err(|e| {
        worker::Error::JsError(
            e.as_string()
                .unwrap_or_else(|| "invalid PROPFIND request".into()),
        )
    })?;
    let req = worker::Request::from(web_req);
    let fetch = worker::Fetch::Request(req);
    let mut resp = fetch.send().await?;
    let status = resp.status_code();
    let text = resp.text().await?;
    Ok((status, text))
}

async fn dav(
    method: worker::Method,
    url: &str,
    username: &str,
    password: &str,
    depth: Option<&str>,
    body: Option<&str>,
    content_type: Option<&str>,
) -> Result<(u16, String)> {
    let headers = worker::Headers::new();
    headers.set("Authorization", &basic_header(username, password))?;
    if let Some(depth) = depth {
        headers.set("Depth", depth)?;
    }
    if let Some(content_type) = content_type {
        headers.set("Content-Type", content_type)?;
    }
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

fn basic_header(username: &str, password: &str) -> String {
    let raw = format!("{username}:{password}");
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    format!("Basic {encoded}")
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

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b':' || b == b'_' || b == b'-' || b == b'.'
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn end_of_tag(xml: &str, from: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = from;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn find_open(xml: &str, local: &str, from: usize) -> Option<(usize, usize, bool)> {
    let bytes = xml.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let next = bytes.get(i + 1).copied().unwrap_or(0);
        if next == b'/' || next == b'!' || next == b'?' {
            i += 1;
            continue;
        }
        let name_start = i + 1;
        let mut j = name_start;
        while j < bytes.len() && is_name_byte(bytes[j]) {
            j += 1;
        }
        if j == name_start {
            i += 1;
            continue;
        }
        let name = &xml[name_start..j];
        if !local_name(name).eq_ignore_ascii_case(local) {
            i = j;
            continue;
        }
        let tag_end = end_of_tag(xml, j)?;
        let tag = xml[i..tag_end].trim_end();
        let self_closing = tag.ends_with("/>");
        return Some((i, tag_end, self_closing));
    }
    None
}

fn find_close(xml: &str, local: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = xml.as_bytes();
    let mut i = from;
    while i + 1 < bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' {
            let name_start = i + 2;
            let mut j = name_start;
            while j < bytes.len() && is_name_byte(bytes[j]) {
                j += 1;
            }
            let name = &xml[name_start..j];
            if local_name(name).eq_ignore_ascii_case(local) {
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'>') {
                    return Some((i, j + 1));
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    None
}

fn matching_close(xml: &str, local: &str, content_start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut pos = content_start;
    while depth > 0 {
        let next_open = find_open(xml, local, pos);
        let next_close = find_close(xml, local, pos);
        match (next_open, next_close) {
            (Some((os, oe, self_closing)), Some((cs, ce))) if os < cs => {
                if !self_closing {
                    depth += 1;
                }
                if oe <= pos {
                    return None;
                }
                pos = oe;
                let _ = (cs, ce);
            }
            (_, Some((cs, ce))) => {
                depth -= 1;
                if depth == 0 {
                    return Some(cs);
                }
                pos = ce;
            }
            _ => return None,
        }
    }
    None
}

fn first_inner(xml: &str, local: &str) -> Option<String> {
    let (_start, open_end, self_closing) = find_open(xml, local, 0)?;
    if self_closing {
        return Some(String::new());
    }
    let close_at = matching_close(xml, local, open_end)?;
    if close_at < open_end {
        return None;
    }
    Some(xml[open_end..close_at].to_string())
}

fn element_inners(xml: &str, local: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some((_start, open_end, self_closing)) = find_open(xml, local, pos) {
        if self_closing {
            out.push(String::new());
            pos = open_end;
            continue;
        }
        let Some(close_at) = matching_close(xml, local, open_end) else {
            break;
        };
        if close_at < open_end {
            break;
        }
        out.push(xml[open_end..close_at].to_string());
        pos = find_close(xml, local, close_at)
            .map(|(_, end)| end)
            .unwrap_or(close_at.saturating_add(1));
    }
    out
}

fn has_element(xml: &str, local: &str) -> bool {
    find_open(xml, local, 0).is_some()
}

fn href_text(xml: &str) -> Option<String> {
    let inner = first_inner(xml, "href")?;
    let text = xml_text(&inner).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn xml_text(inner: &str) -> String {
    let trimmed = inner.trim().trim_start_matches('\u{feff}');
    if let Some(start) = trimmed.find("<![CDATA[") {
        let after = start + "<![CDATA[".len();
        if let Some(rel) = trimmed[after..].find("]]>") {
            return trimmed[after..after + rel].to_string();
        }
    }
    decode_entities(trimmed)
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(end) = rest.find(';') {
            let entity = &rest[1..end];
            let ch = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                s if s.starts_with('#') => {
                    let num = if let Some(hex) = s.strip_prefix("#x").or_else(|| s.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        s[1..].parse().ok()
                    };
                    num.and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = ch {
                out.push(ch);
                rest = &rest[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}
