use flock_core::{Direction, Link, SyncFlow};
use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize};
use worker::d1::{D1Database, D1PreparedStatement, D1Type};
use worker::{Env, Error, Result};

#[derive(Serialize)]
pub struct AccountOut {
    pub id: String,
    pub provider: String,
    pub label: String,
}

#[derive(Serialize)]
pub struct CalendarOut {
    pub id: String,
    pub account_id: String,
    pub title: String,
    pub writable: bool,
    pub provider: String,
    pub account_label: String,
    pub remote_id: String,
}

#[derive(Serialize)]
pub struct FlowOut {
    pub id: String,
    pub name: String,
    pub calendar_a: String,
    pub calendar_b: String,
    pub calendar_a_title: String,
    pub calendar_b_title: String,
    pub direction: Direction,
    pub busy_only: bool,
    pub propagate_deletes: bool,
    pub ignore_all_day: bool,
    pub interval_minutes: u32,
    pub enabled: bool,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub last_summary: Option<String>,
}

#[derive(Serialize)]
pub struct ActivityOut {
    pub at: String,
    pub flow_id: Option<String>,
    pub message: String,
}

pub struct FlowRecord {
    pub flow: SyncFlow,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub last_summary: Option<String>,
    pub calendar_a_title: String,
    pub calendar_b_title: String,
}

pub struct AccountSecret {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub secret_blob: String,
}

pub struct CalendarAccount {
    pub calendar_id: String,
    pub remote_id: String,
    pub account_id: String,
    pub provider: String,
    pub secret_blob: String,
    pub writable: bool,
    pub title: String,
    pub account_label: String,
}

pub struct RemoteCalendarIn {
    pub remote_id: String,
    pub title: String,
    pub writable: bool,
    pub extra_json: String,
}

pub fn open(env: &Env) -> Result<D1Database> {
    env.d1("DB")
}

pub fn direction_str(direction: &Direction) -> &'static str {
    match direction {
        Direction::AToB => "a_to_b",
        Direction::BToA => "b_to_a",
        Direction::Both => "both",
    }
}

pub fn direction_from(value: &str) -> Result<Direction> {
    match value {
        "a_to_b" => Ok(Direction::AToB),
        "b_to_a" => Ok(Direction::BToA),
        "both" => Ok(Direction::Both),
        _ => Err(Error::RustError("invalid direction".into())),
    }
}

pub async fn list_accounts(db: &D1Database) -> Result<Vec<AccountOut>> {
    let rows: Vec<AccountRow> = query(
        db,
        "SELECT id, provider, label FROM accounts ORDER BY created_at",
        &[],
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| AccountOut {
            id: row.id,
            provider: row.provider,
            label: row.label,
        })
        .collect())
}

pub async fn get_account(db: &D1Database, id: &str) -> Result<Option<AccountSecret>> {
    let row: Option<AccountSecretRow> = query_one(
        db,
        "SELECT id, provider, label, secret_blob FROM accounts WHERE id = ?1",
        &[D1Type::Text(id)],
    )
    .await?;
    Ok(row.map(|row| AccountSecret {
        id: row.id,
        provider: row.provider,
        label: row.label,
        secret_blob: row.secret_blob,
    }))
}

pub async fn insert_account(
    db: &D1Database,
    id: &str,
    provider: &str,
    label: &str,
    secret_blob: &str,
    created_at: &str,
) -> Result<()> {
    run(
        db,
        "INSERT INTO accounts (id, provider, label, secret_blob, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[
            D1Type::Text(id),
            D1Type::Text(provider),
            D1Type::Text(label),
            D1Type::Text(secret_blob),
            D1Type::Text(created_at),
        ],
    )
    .await
}

pub async fn update_secret(db: &D1Database, account_id: &str, secret_blob: &str) -> Result<()> {
    run(
        db,
        "UPDATE accounts SET secret_blob = ?1 WHERE id = ?2",
        &[D1Type::Text(secret_blob), D1Type::Text(account_id)],
    )
    .await
}

pub async fn delete_account(db: &D1Database, id: &str) -> Result<bool> {
    let existing: Option<IdRow> = query_one(
        db,
        "SELECT id FROM accounts WHERE id = ?1",
        &[D1Type::Text(id)],
    )
    .await?;
    if existing.is_none() {
        return Ok(false);
    }
    let id_bind = [D1Type::Text(id)];
    run(
        db,
        "DELETE FROM links WHERE flow_id IN (
            SELECT id FROM flows WHERE calendar_a IN (SELECT id FROM calendars WHERE account_id = ?1)
               OR calendar_b IN (SELECT id FROM calendars WHERE account_id = ?1)
        )",
        &id_bind,
    )
    .await?;
    run(
        db,
        "DELETE FROM cursors WHERE flow_id IN (
            SELECT id FROM flows WHERE calendar_a IN (SELECT id FROM calendars WHERE account_id = ?1)
               OR calendar_b IN (SELECT id FROM calendars WHERE account_id = ?1)
        )",
        &id_bind,
    )
    .await?;
    run(
        db,
        "DELETE FROM flows WHERE calendar_a IN (SELECT id FROM calendars WHERE account_id = ?1)
            OR calendar_b IN (SELECT id FROM calendars WHERE account_id = ?1)",
        &id_bind,
    )
    .await?;
    run(
        db,
        "DELETE FROM calendars WHERE account_id = ?1",
        &id_bind,
    )
    .await?;
    run(db, "DELETE FROM accounts WHERE id = ?1", &id_bind).await?;
    Ok(true)
}

pub async fn upsert_calendars(
    db: &D1Database,
    account_id: &str,
    calendars: &[RemoteCalendarIn],
) -> Result<Vec<CalendarOut>> {
    for calendar in calendars {
        let id = crate::auth::random_id()?;
        let writable = if calendar.writable { 1 } else { 0 };
        let extra = if calendar.extra_json.is_empty() {
            "{}"
        } else {
            calendar.extra_json.as_str()
        };
        run(
            db,
            "INSERT INTO calendars (id, account_id, remote_id, title, writable, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account_id, remote_id) DO UPDATE SET
               title = excluded.title,
               writable = excluded.writable,
               extra_json = excluded.extra_json",
            &[
                D1Type::Text(&id),
                D1Type::Text(account_id),
                D1Type::Text(&calendar.remote_id),
                D1Type::Text(&calendar.title),
                D1Type::Integer(writable),
                D1Type::Text(extra),
            ],
        )
        .await?;
    }
    list_calendars_for_account(db, account_id).await
}

pub async fn list_calendars(db: &D1Database) -> Result<Vec<CalendarOut>> {
    let rows: Vec<CalendarJoinRow> = query(
        db,
        "SELECT c.id, c.account_id, c.title, c.writable, c.remote_id, a.provider, a.label AS account_label
         FROM calendars c
         JOIN accounts a ON a.id = c.account_id
         ORDER BY a.label, c.title",
        &[],
    )
    .await?;
    Ok(rows.into_iter().map(calendar_out).collect())
}

pub async fn list_calendars_for_account(
    db: &D1Database,
    account_id: &str,
) -> Result<Vec<CalendarOut>> {
    let rows: Vec<CalendarJoinRow> = query(
        db,
        "SELECT c.id, c.account_id, c.title, c.writable, c.remote_id, a.provider, a.label AS account_label
         FROM calendars c
         JOIN accounts a ON a.id = c.account_id
         WHERE c.account_id = ?1
         ORDER BY c.title",
        &[D1Type::Text(account_id)],
    )
    .await?;
    Ok(rows.into_iter().map(calendar_out).collect())
}

pub async fn calendar_account(
    db: &D1Database,
    calendar_id: &str,
) -> Result<Option<CalendarAccount>> {
    let row: Option<CalendarAccountRow> = query_one(
        db,
        "SELECT c.id AS calendar_id, c.remote_id, c.writable, c.account_id, c.title,
                a.provider, a.secret_blob, a.label AS account_label
         FROM calendars c
         JOIN accounts a ON a.id = c.account_id
         WHERE c.id = ?1",
        &[D1Type::Text(calendar_id)],
    )
    .await?;
    Ok(row.map(|row| CalendarAccount {
        calendar_id: row.calendar_id,
        remote_id: row.remote_id,
        account_id: row.account_id,
        provider: row.provider,
        secret_blob: row.secret_blob,
        writable: row.writable != 0,
        title: row.title,
        account_label: row.account_label,
    }))
}

pub async fn list_flows(db: &D1Database) -> Result<Vec<FlowOut>> {
    let rows = flow_rows(
        db,
        "SELECT f.id, f.name, f.calendar_a, f.calendar_b, f.direction, f.busy_only,
                f.propagate_deletes, f.ignore_all_day, f.interval_minutes, f.enabled,
                f.next_run_at, f.last_run_at, f.last_summary,
                COALESCE(ca.title, '') AS calendar_a_title,
                COALESCE(cb.title, '') AS calendar_b_title
         FROM flows f
         LEFT JOIN calendars ca ON ca.id = f.calendar_a
         LEFT JOIN calendars cb ON cb.id = f.calendar_b
         ORDER BY f.name",
        &[],
    )
    .await?;
    rows.into_iter().map(flow_out).collect()
}

pub async fn get_flow(db: &D1Database, id: &str) -> Result<Option<FlowRecord>> {
    let mut rows = flow_rows(
        db,
        "SELECT f.id, f.name, f.calendar_a, f.calendar_b, f.direction, f.busy_only,
                f.propagate_deletes, f.ignore_all_day, f.interval_minutes, f.enabled,
                f.next_run_at, f.last_run_at, f.last_summary,
                COALESCE(ca.title, '') AS calendar_a_title,
                COALESCE(cb.title, '') AS calendar_b_title
         FROM flows f
         LEFT JOIN calendars ca ON ca.id = f.calendar_a
         LEFT JOIN calendars cb ON cb.id = f.calendar_b
         WHERE f.id = ?1",
        &[D1Type::Text(id)],
    )
    .await?;
    Ok(rows.pop())
}

pub async fn due_flows(db: &D1Database, now_unix: &str) -> Result<Vec<FlowRecord>> {
    flow_rows(
        db,
        "SELECT f.id, f.name, f.calendar_a, f.calendar_b, f.direction, f.busy_only,
                f.propagate_deletes, f.ignore_all_day, f.interval_minutes, f.enabled,
                f.next_run_at, f.last_run_at, f.last_summary,
                COALESCE(ca.title, '') AS calendar_a_title,
                COALESCE(cb.title, '') AS calendar_b_title
         FROM flows f
         LEFT JOIN calendars ca ON ca.id = f.calendar_a
         LEFT JOIN calendars cb ON cb.id = f.calendar_b
         WHERE f.enabled = 1
           AND (f.next_run_at IS NULL OR CAST(f.next_run_at AS INTEGER) <= CAST(?1 AS INTEGER))",
        &[D1Type::Text(now_unix)],
    )
    .await
}

pub async fn insert_flow(
    db: &D1Database,
    id: &str,
    name: &str,
    calendar_a: &str,
    calendar_b: &str,
    direction: &Direction,
    busy_only: bool,
    propagate_deletes: bool,
    ignore_all_day: bool,
    interval_minutes: i32,
) -> Result<()> {
    run(
        db,
        "INSERT INTO flows (
            id, name, calendar_a, calendar_b, direction, busy_only, propagate_deletes,
            ignore_all_day, interval_minutes, enabled, next_run_at, last_run_at, last_summary
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, NULL, NULL)",
        &[
            D1Type::Text(id),
            D1Type::Text(name),
            D1Type::Text(calendar_a),
            D1Type::Text(calendar_b),
            D1Type::Text(direction_str(direction)),
            D1Type::Integer(bool_int(busy_only)),
            D1Type::Integer(bool_int(propagate_deletes)),
            D1Type::Integer(bool_int(ignore_all_day)),
            D1Type::Integer(interval_minutes),
        ],
    )
    .await
}

pub async fn delete_flow(db: &D1Database, id: &str) -> Result<bool> {
    let existing: Option<IdRow> =
        query_one(db, "SELECT id FROM flows WHERE id = ?1", &[D1Type::Text(id)]).await?;
    if existing.is_none() {
        return Ok(false);
    }
    let id_bind = [D1Type::Text(id)];
    run(db, "DELETE FROM links WHERE flow_id = ?1", &id_bind).await?;
    run(db, "DELETE FROM cursors WHERE flow_id = ?1", &id_bind).await?;
    run(db, "DELETE FROM flows WHERE id = ?1", &id_bind).await?;
    Ok(true)
}

pub async fn save_run_state(
    db: &D1Database,
    id: &str,
    enabled: bool,
    next_run_at: Option<&str>,
    last_run_at: &str,
    last_summary: &str,
) -> Result<()> {
    let next = match next_run_at {
        Some(value) => D1Type::Text(value),
        None => D1Type::Null,
    };
    run(
        db,
        "UPDATE flows
         SET enabled = ?1, next_run_at = ?2, last_run_at = ?3, last_summary = ?4
         WHERE id = ?5",
        &[
            D1Type::Integer(bool_int(enabled)),
            next,
            D1Type::Text(last_run_at),
            D1Type::Text(last_summary),
            D1Type::Text(id),
        ],
    )
    .await
}

pub async fn list_links(db: &D1Database, flow_id: &str) -> Result<Vec<Link>> {
    let rows: Vec<LinkRow> = query(
        db,
        "SELECT flow_id, event_a, event_b, hash_a, hash_b, tombstone
         FROM links WHERE flow_id = ?1",
        &[D1Type::Text(flow_id)],
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Link {
            flow_id: row.flow_id,
            event_a: row.event_a,
            event_b: row.event_b,
            hash_a: row.hash_a,
            hash_b: row.hash_b,
            tombstone: row.tombstone != 0,
        })
        .collect())
}

pub async fn replace_links(db: &D1Database, flow_id: &str, links: &[Link]) -> Result<()> {
    run(
        db,
        "DELETE FROM links WHERE flow_id = ?1",
        &[D1Type::Text(flow_id)],
    )
    .await?;
    for link in links {
        let tombstone = bool_int(link.tombstone);
        let event_a = opt_text(&link.event_a);
        let event_b = opt_text(&link.event_b);
        run(
            db,
            "INSERT INTO links (flow_id, event_a, event_b, hash_a, hash_b, tombstone)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            &[
                D1Type::Text(flow_id),
                event_a,
                event_b,
                D1Type::Text(&link.hash_a),
                D1Type::Text(&link.hash_b),
                D1Type::Integer(tombstone),
            ],
        )
        .await?;
    }
    Ok(())
}

pub async fn cursors(db: &D1Database, flow_id: &str) -> Result<(Option<String>, Option<String>)> {
    let rows: Vec<CursorRow> = query(
        db,
        "SELECT side, cursor FROM cursors WHERE flow_id = ?1",
        &[D1Type::Text(flow_id)],
    )
    .await?;
    let mut side_a = None;
    let mut side_b = None;
    for row in rows {
        match row.side.as_str() {
            "a" => side_a = row.cursor,
            "b" => side_b = row.cursor,
            _ => {}
        }
    }
    Ok((side_a, side_b))
}

pub async fn set_cursor(
    db: &D1Database,
    flow_id: &str,
    side: &str,
    cursor: Option<&str>,
) -> Result<()> {
    let cursor = match cursor {
        Some(value) => D1Type::Text(value),
        None => D1Type::Null,
    };
    run(
        db,
        "INSERT INTO cursors (flow_id, side, cursor) VALUES (?1, ?2, ?3)
         ON CONFLICT(flow_id, side) DO UPDATE SET cursor = excluded.cursor",
        &[D1Type::Text(flow_id), D1Type::Text(side), cursor],
    )
    .await
}

pub async fn log_activity(
    db: &D1Database,
    at: &str,
    flow_id: Option<&str>,
    message: &str,
) -> Result<()> {
    let flow = match flow_id {
        Some(id) => D1Type::Text(id),
        None => D1Type::Null,
    };
    run(
        db,
        "INSERT INTO activity (at, flow_id, message) VALUES (?1, ?2, ?3)",
        &[D1Type::Text(at), flow, D1Type::Text(message)],
    )
    .await?;
    let _ = cap_activity(db).await;
    Ok(())
}

pub async fn list_activity(db: &D1Database) -> Result<Vec<ActivityOut>> {
    let rows: Vec<ActivityRow> = query(
        db,
        "SELECT at, flow_id, message FROM activity ORDER BY id DESC LIMIT 50",
        &[],
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| ActivityOut {
            at: row.at,
            flow_id: row.flow_id,
            message: row.message,
        })
        .collect())
}

pub async fn cap_activity(db: &D1Database) -> Result<()> {
    let row: Option<ActivityIdRow> = query_one(
        db,
        "SELECT id FROM activity ORDER BY id DESC LIMIT 1 OFFSET 200",
        &[],
    )
    .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let cutoff = row.id.to_string();
    run(
        db,
        "DELETE FROM activity WHERE id <= CAST(?1 AS INTEGER)",
        &[D1Type::Text(&cutoff)],
    )
    .await
}

pub fn flow_out(record: FlowRecord) -> Result<FlowOut> {
    Ok(FlowOut {
        id: record.flow.id,
        name: record.flow.name,
        calendar_a: record.flow.calendar_a,
        calendar_b: record.flow.calendar_b,
        calendar_a_title: record.calendar_a_title,
        calendar_b_title: record.calendar_b_title,
        direction: record.flow.direction,
        busy_only: record.flow.busy_only,
        propagate_deletes: record.flow.propagate_deletes,
        ignore_all_day: record.flow.ignore_all_day,
        interval_minutes: record.flow.interval_minutes,
        enabled: record.flow.enabled,
        next_run_at: record.next_run_at,
        last_run_at: record.last_run_at,
        last_summary: record.last_summary,
    })
}

fn calendar_out(row: CalendarJoinRow) -> CalendarOut {
    CalendarOut {
        id: row.id,
        account_id: row.account_id,
        title: row.title,
        writable: row.writable != 0,
        provider: row.provider,
        account_label: row.account_label,
        remote_id: row.remote_id,
    }
}

async fn flow_rows(db: &D1Database, sql: &str, binds: &[D1Type<'_>]) -> Result<Vec<FlowRecord>> {
    let rows: Vec<FlowRow> = query(db, sql, binds).await?;
    rows.into_iter().map(flow_record).collect()
}

fn flow_record(row: FlowRow) -> Result<FlowRecord> {
    let interval = u32::try_from(row.interval_minutes).unwrap_or(0);
    Ok(FlowRecord {
        flow: SyncFlow {
            id: row.id,
            name: row.name,
            calendar_a: row.calendar_a,
            calendar_b: row.calendar_b,
            direction: direction_from(&row.direction)?,
            busy_only: row.busy_only != 0,
            propagate_deletes: row.propagate_deletes != 0,
            ignore_all_day: row.ignore_all_day != 0,
            interval_minutes: interval,
            enabled: row.enabled != 0,
        },
        next_run_at: row.next_run_at,
        last_run_at: row.last_run_at,
        last_summary: row.last_summary,
        calendar_a_title: row.calendar_a_title,
        calendar_b_title: row.calendar_b_title,
    })
}

fn bool_int(value: bool) -> i32 {
    if value {
        1
    } else {
        0
    }
}

fn opt_text(value: &Option<String>) -> D1Type<'_> {
    match value {
        Some(text) => D1Type::Text(text),
        None => D1Type::Null,
    }
}

fn prepare(db: &D1Database, sql: &str, binds: &[D1Type<'_>]) -> Result<D1PreparedStatement> {
    let stmt = db.prepare(sql);
    if binds.is_empty() {
        Ok(stmt)
    } else {
        stmt.bind_refs(binds)
    }
}

async fn run(db: &D1Database, sql: &str, binds: &[D1Type<'_>]) -> Result<()> {
    prepare(db, sql, binds)?.run().await?;
    Ok(())
}

async fn query<T: for<'de> Deserialize<'de>>(
    db: &D1Database,
    sql: &str,
    binds: &[D1Type<'_>],
) -> Result<Vec<T>> {
    let result = prepare(db, sql, binds)?.all().await?;
    Ok(result.results()?)
}

async fn query_one<T: for<'de> Deserialize<'de>>(
    db: &D1Database,
    sql: &str,
    binds: &[D1Type<'_>],
) -> Result<Option<T>> {
    prepare(db, sql, binds)?.first(None).await
}

fn de_i64<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    struct Vis;
    impl Visitor<'_> for Vis {
        type Value = i64;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("integer")
        }
        fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<i64, E> {
            Ok(value)
        }
        fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<i64, E> {
            Ok(value as i64)
        }
        fn visit_f64<E: serde::de::Error>(self, value: f64) -> std::result::Result<i64, E> {
            Ok(value as i64)
        }
        fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<i64, E> {
            value.parse::<i64>().map_err(E::custom)
        }
    }
    deserializer.deserialize_any(Vis)
}

#[derive(Deserialize)]
struct AccountRow {
    id: String,
    provider: String,
    label: String,
}

#[derive(Deserialize)]
struct AccountSecretRow {
    id: String,
    provider: String,
    label: String,
    secret_blob: String,
}

#[derive(Deserialize)]
struct IdRow {
    id: String,
}

#[derive(Deserialize)]
struct CalendarJoinRow {
    id: String,
    account_id: String,
    title: String,
    #[serde(deserialize_with = "de_i64")]
    writable: i64,
    remote_id: String,
    provider: String,
    account_label: String,
}

#[derive(Deserialize)]
struct CalendarAccountRow {
    calendar_id: String,
    remote_id: String,
    #[serde(deserialize_with = "de_i64")]
    writable: i64,
    account_id: String,
    title: String,
    provider: String,
    secret_blob: String,
    account_label: String,
}

#[derive(Deserialize)]
struct FlowRow {
    id: String,
    name: String,
    calendar_a: String,
    calendar_b: String,
    direction: String,
    #[serde(deserialize_with = "de_i64")]
    busy_only: i64,
    #[serde(deserialize_with = "de_i64")]
    propagate_deletes: i64,
    #[serde(deserialize_with = "de_i64")]
    ignore_all_day: i64,
    #[serde(deserialize_with = "de_i64")]
    interval_minutes: i64,
    #[serde(deserialize_with = "de_i64")]
    enabled: i64,
    next_run_at: Option<String>,
    last_run_at: Option<String>,
    last_summary: Option<String>,
    calendar_a_title: String,
    calendar_b_title: String,
}

#[derive(Deserialize)]
struct LinkRow {
    flow_id: String,
    event_a: Option<String>,
    event_b: Option<String>,
    hash_a: String,
    hash_b: String,
    #[serde(deserialize_with = "de_i64")]
    tombstone: i64,
}

#[derive(Deserialize)]
struct CursorRow {
    side: String,
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct ActivityRow {
    at: String,
    flow_id: Option<String>,
    message: String,
}

#[derive(Deserialize)]
struct ActivityIdRow {
    #[serde(deserialize_with = "de_i64")]
    id: i64,
}
