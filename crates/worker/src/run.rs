use std::collections::HashSet;

use flock_core::{
    plan, would_delete_count, Action, Link, SyncFlow, MAX_DELETES, MAX_WRITES_PER_RUN,
};
use serde_json::Value;
use worker::d1::D1Database;
use worker::{Env, Error, Result};

use crate::auth;
use crate::db;
use crate::providers::{self, ApplyOutcome};

pub enum Kind {
    Apply,
    Run,
    Cron,
}

pub enum Outcome {
    NotFound,
    Disabled,
    NeedsReview { deletes: usize },
    Applied {
        creates: usize,
        updates: usize,
        deletes: usize,
        applied: usize,
        partial: bool,
    },
    ProviderFailed,
}

pub struct Preview {
    pub creates: usize,
    pub updates: usize,
    pub deletes: usize,
    pub actions: Vec<Action>,
}

struct SideFetch {
    events: Vec<flock_core::EventSnapshot>,
    deleted: Vec<String>,
    final_cursor: Option<String>,
}

struct Counts {
    creates: usize,
    updates: usize,
    deletes: usize,
}

pub async fn cron(env: &Env) -> Result<()> {
    let db = db::open(env)?;
    let token_key = auth::read_secret(env, "TOKEN_KEY")?;
    let now = auth::unix_now().to_string();
    let due = db::due_flows(&db, &now).await?;
    for record in due {
        let id = record.flow.id.clone();
        let interval = record.flow.interval_minutes;
        match execute(&db, &token_key, &id, Kind::Cron).await {
            Ok(Outcome::ProviderFailed) | Err(_) => {
                let at = auth::unix_now().to_string();
                let _ = db::log_activity(&db, &at, Some(&id), "run failed").await;
                let next = plus_minutes(&at, interval);
                let _ = db::save_run_state(&db, &id, true, Some(&next), &at, "run failed").await;
            }
            Ok(_) => {}
        }
    }
    let _ = db::cap_activity(&db).await;
    Ok(())
}

pub async fn preview(db: &D1Database, token_key: &str, flow_id: &str) -> Result<Option<Preview>> {
    let Some(loaded) = load_plan(db, token_key, flow_id).await? else {
        return Ok(None);
    };
    let counts = counts_of(&loaded.actions);
    let mut actions = loaded.actions;
    if actions.len() > 100 {
        actions.truncate(100);
    }
    Ok(Some(Preview {
        creates: counts.creates,
        updates: counts.updates,
        deletes: counts.deletes,
        actions,
    }))
}

pub async fn execute(
    db: &D1Database,
    token_key: &str,
    flow_id: &str,
    kind: Kind,
) -> Result<Outcome> {
    let Some(record) = db::get_flow(db, flow_id).await? else {
        return Ok(Outcome::NotFound);
    };
    if matches!(kind, Kind::Run | Kind::Cron) && !record.flow.enabled {
        return Ok(Outcome::Disabled);
    }
    let Some(loaded) = load_plan(db, token_key, flow_id).await? else {
        return Ok(Outcome::NotFound);
    };
    let counts = counts_of(&loaded.actions);
    let deletes = would_delete_count(&loaded.actions);
    let now = auth::unix_now().to_string();
    if deletes > MAX_DELETES {
        let next = if matches!(kind, Kind::Cron) {
            Some(plus_minutes(&now, record.flow.interval_minutes))
        } else {
            record.next_run_at.clone()
        };
        db::save_run_state(
            db,
            flow_id,
            record.flow.enabled,
            next.as_deref(),
            &now,
            "needs review",
        )
        .await?;
        db::log_activity(db, &now, Some(flow_id), "needs review").await?;
        return Ok(Outcome::NeedsReview { deletes });
    }

    let total = loaded.actions.len();
    let limit = total.min(MAX_WRITES_PER_RUN);
    let partial = total > MAX_WRITES_PER_RUN;
    let mut applied_pairs = Vec::with_capacity(limit);
    for action in loaded.actions.iter().take(limit) {
        match apply_one(db, token_key, &loaded.flow, action).await {
            Ok(outcome) => applied_pairs.push((action.clone(), outcome)),
            Err(_) => {
                let links = links_to_store(
                    flow_id,
                    &loaded.old_links,
                    &loaded.new_links,
                    &loaded.flow,
                    &applied_pairs,
                    true,
                );
                let _ = db::replace_links(db, flow_id, &links).await;
                let _ = db::save_run_state(
                    db,
                    flow_id,
                    record.flow.enabled,
                    record.next_run_at.as_deref(),
                    &now,
                    "provider request failed",
                )
                .await;
                let _ = db::log_activity(db, &now, Some(flow_id), "provider request failed").await;
                if matches!(kind, Kind::Cron) {
                    let next = plus_minutes(&now, record.flow.interval_minutes);
                    let _ = db::save_run_state(
                        db,
                        flow_id,
                        true,
                        Some(&next),
                        &now,
                        "provider request failed",
                    )
                    .await;
                }
                return Ok(Outcome::ProviderFailed);
            }
        }
    }

    let links = links_to_store(
        flow_id,
        &loaded.old_links,
        &loaded.new_links,
        &loaded.flow,
        &applied_pairs,
        partial,
    );
    db::replace_links(db, flow_id, &links).await?;
    if !partial {
        db::set_cursor(db, flow_id, "a", loaded.cursor_a.as_deref()).await?;
        db::set_cursor(db, flow_id, "b", loaded.cursor_b.as_deref()).await?;
    }

    let summary = if partial {
        format!(
            "partial {}/{} creates={} updates={} deletes={}",
            limit, total, counts.creates, counts.updates, counts.deletes
        )
    } else {
        format!(
            "applied creates={} updates={} deletes={}",
            counts.creates, counts.updates, counts.deletes
        )
    };
    let enabled = match kind {
        Kind::Apply => true,
        Kind::Run | Kind::Cron => true,
    };
    let next = plus_minutes(&now, record.flow.interval_minutes);
    db::save_run_state(db, flow_id, enabled, Some(&next), &now, &summary).await?;
    db::log_activity(db, &now, Some(flow_id), &summary).await?;
    Ok(Outcome::Applied {
        creates: counts.creates,
        updates: counts.updates,
        deletes: counts.deletes,
        applied: limit,
        partial,
    })
}

struct LoadedPlan {
    flow: SyncFlow,
    actions: Vec<Action>,
    old_links: Vec<Link>,
    new_links: Vec<Link>,
    cursor_a: Option<String>,
    cursor_b: Option<String>,
}

async fn load_plan(
    db: &D1Database,
    token_key: &str,
    flow_id: &str,
) -> Result<Option<LoadedPlan>> {
    let Some(record) = db::get_flow(db, flow_id).await? else {
        return Ok(None);
    };
    let (stored_a, stored_b) = db::cursors(db, flow_id).await?;
    let side_a = fetch_side(db, token_key, &record.flow.calendar_a, stored_a).await?;
    let side_b = fetch_side(db, token_key, &record.flow.calendar_b, stored_b).await?;
    let old_links = db::list_links(db, flow_id).await?;
    let (actions, new_links) = plan(
        &record.flow,
        &side_a.events,
        &side_b.events,
        &side_a.deleted,
        &side_b.deleted,
        &old_links,
    );
    Ok(Some(LoadedPlan {
        flow: record.flow,
        actions,
        old_links,
        new_links,
        cursor_a: side_a.final_cursor,
        cursor_b: side_b.final_cursor,
    }))
}

async fn fetch_side(
    db: &D1Database,
    token_key: &str,
    calendar_id: &str,
    stored_cursor: Option<String>,
) -> Result<SideFetch> {
    let calendar = db::calendar_account(db, calendar_id)
        .await?
        .ok_or_else(|| Error::RustError("calendar missing".into()))?;
    let mut secret = auth::decrypt_json(token_key, &calendar.secret_blob)?;
    let mut events = Vec::new();
    let mut deleted = Vec::new();
    let mut cursor = stored_cursor;
    let mut final_cursor = cursor.clone();
    for _ in 0..2 {
        let page = providers::fetch_page(
            &calendar.provider,
            &secret,
            &calendar.remote_id,
            cursor.as_deref(),
        )
        .await
        .map_err(|_| Error::RustError("provider request failed".into()))?;
        if let Some(update) = page.secret_update.as_ref() {
            persist_secret(db, token_key, &calendar.account_id, &mut secret, update).await?;
        }
        for mut event in page.events {
            event.calendar_id = calendar_id.to_string();
            events.push(event);
        }
        deleted.extend(page.deleted_ids);
        final_cursor = page.next_cursor.clone();
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(SideFetch {
        events,
        deleted,
        final_cursor,
    })
}

async fn apply_one(
    db: &D1Database,
    token_key: &str,
    flow: &SyncFlow,
    action: &Action,
) -> Result<ApplyOutcome> {
    let _ = flow;
    let local_id = action_calendar(action);
    let calendar = db::calendar_account(db, local_id)
        .await?
        .ok_or_else(|| Error::RustError("calendar missing".into()))?;
    let mut secret = auth::decrypt_json(token_key, &calendar.secret_blob)?;
    let remote_action = retarget(action, &calendar.remote_id);
    let outcome = providers::apply_action(
        &calendar.provider,
        &secret,
        &calendar.remote_id,
        &remote_action,
    )
    .await
    .map_err(|_| Error::RustError("provider request failed".into()))?;
    if let Some(update) = outcome.secret_update.as_ref() {
        persist_secret(db, token_key, &calendar.account_id, &mut secret, update).await?;
    }
    Ok(outcome)
}

async fn persist_secret(
    db: &D1Database,
    token_key: &str,
    account_id: &str,
    secret: &mut Value,
    update: &Value,
) -> Result<()> {
    if update.is_null() {
        return Ok(());
    }
    auth::merge_secret(secret, update);
    let blob = auth::encrypt_json(token_key, secret)?;
    db::update_secret(db, account_id, &blob).await
}

fn action_calendar(action: &Action) -> &str {
    match action {
        Action::Create { calendar_id, .. }
        | Action::Update { calendar_id, .. }
        | Action::Delete { calendar_id, .. } => calendar_id,
    }
}

fn retarget(action: &Action, remote_id: &str) -> Action {
    let mut copy = action.clone();
    let calendar_id = match &mut copy {
        Action::Create { calendar_id, .. }
        | Action::Update { calendar_id, .. }
        | Action::Delete { calendar_id, .. } => calendar_id,
    };
    *calendar_id = remote_id.to_string();
    copy
}

fn links_to_store(
    flow_id: &str,
    old: &[Link],
    planned: &[Link],
    flow: &SyncFlow,
    applied: &[(Action, ApplyOutcome)],
    partial: bool,
) -> Vec<Link> {
    let mut planned = planned.to_vec();
    for link in &mut planned {
        link.flow_id = flow_id.to_string();
    }
    fill_created_ids(flow, &mut planned, applied);
    if !partial {
        return planned;
    }
    let ids = applied_ids(applied);
    let mut kept: Vec<Link> = old
        .iter()
        .filter(|link| !mentions(link, &ids))
        .cloned()
        .map(|mut link| {
            link.flow_id = flow_id.to_string();
            link
        })
        .collect();
    kept.extend(planned.into_iter().filter(|link| mentions(link, &ids)));
    kept
}

fn fill_created_ids(flow: &SyncFlow, links: &mut [Link], applied: &[(Action, ApplyOutcome)]) {
    for (action, outcome) in applied {
        let Some(new_id) = outcome.new_event_id.as_ref() else {
            continue;
        };
        let Action::Create {
            calendar_id,
            source_event_id,
            ..
        } = action
        else {
            continue;
        };
        let dest_is_b = calendar_id == &flow.calendar_b;
        let dest_is_a = calendar_id == &flow.calendar_a;
        for link in links.iter_mut() {
            if dest_is_b && link.event_a.as_deref() == Some(source_event_id.as_str()) {
                let placeholder = link.event_b.is_none()
                    || link.event_b.as_deref() == Some(source_event_id.as_str());
                if placeholder {
                    link.event_b = Some(new_id.clone());
                }
            } else if dest_is_a && link.event_b.as_deref() == Some(source_event_id.as_str()) {
                let placeholder = link.event_a.is_none()
                    || link.event_a.as_deref() == Some(source_event_id.as_str());
                if placeholder {
                    link.event_a = Some(new_id.clone());
                }
            }
        }
    }
}

fn applied_ids(applied: &[(Action, ApplyOutcome)]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for (action, outcome) in applied {
        match action {
            Action::Create { source_event_id, .. } => {
                ids.insert(source_event_id.clone());
                if let Some(id) = &outcome.new_event_id {
                    ids.insert(id.clone());
                }
            }
            Action::Update {
                event_id,
                source_event_id,
                ..
            } => {
                ids.insert(event_id.clone());
                ids.insert(source_event_id.clone());
            }
            Action::Delete { event_id, .. } => {
                ids.insert(event_id.clone());
            }
        }
    }
    ids
}

fn mentions(link: &Link, ids: &HashSet<String>) -> bool {
    link.event_a.as_ref().is_some_and(|id| ids.contains(id))
        || link.event_b.as_ref().is_some_and(|id| ids.contains(id))
}

fn counts_of(actions: &[Action]) -> Counts {
    let mut counts = Counts {
        creates: 0,
        updates: 0,
        deletes: 0,
    };
    for action in actions {
        match action {
            Action::Create { .. } => counts.creates += 1,
            Action::Update { .. } => counts.updates += 1,
            Action::Delete { .. } => counts.deletes += 1,
        }
    }
    counts
}

fn plus_minutes(now_unix: &str, minutes: u32) -> String {
    let now = now_unix.parse::<u64>().unwrap_or(0);
    now.saturating_add(u64::from(minutes).saturating_mul(60))
        .to_string()
}
