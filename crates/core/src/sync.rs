use crate::model::{
    Action, Availability, Direction, EventSnapshot, Link, SyncFlow, WritePayload,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Serialize)]
struct HashFields<'a> {
    title: &'a str,
    start: &'a str,
    end: &'a str,
    all_day: bool,
    time_zone: &'a str,
    location: &'a str,
    notes: &'a str,
    url: Option<&'a str>,
    availability: Availability,
    recurrence: &'a Option<crate::model::Recurrence>,
}

pub fn content_hash(event: &EventSnapshot) -> String {
    let fields = HashFields {
        title: &event.title,
        start: &event.start_rfc3339,
        end: &event.end_rfc3339,
        all_day: event.all_day,
        time_zone: &event.time_zone,
        location: &event.location,
        notes: &event.notes,
        url: event.url.as_deref(),
        availability: event.availability,
        recurrence: &event.recurrence,
    };
    serde_json::to_string(&fields).unwrap_or_default()
}

pub fn plan(
    flow: &SyncFlow,
    events_a: &[EventSnapshot],
    events_b: &[EventSnapshot],
    deleted_a: &[String],
    deleted_b: &[String],
    links: &[Link],
) -> (Vec<Action>, Vec<Link>) {
    let deleted_a = as_set(deleted_a);
    let deleted_b = as_set(deleted_b);
    let index_a = index_events(events_a, &deleted_a);
    let index_b = index_events(events_b, &deleted_b);

    // Ids already stored on a link are not free to match or create.
    let mut claimed_a: HashSet<&str> = HashSet::new();
    let mut claimed_b: HashSet<&str> = HashSet::new();
    for link in links {
        if let Some(id) = link.event_a.as_deref() {
            claimed_a.insert(id);
        }
        if let Some(id) = link.event_b.as_deref() {
            claimed_b.insert(id);
        }
    }

    let mut actions = Vec::new();
    let mut out_links = Vec::new();

    for link in links {
        if skip_all_day_link(flow, link, &index_a, &index_b) {
            out_links.push(link.clone());
            continue;
        }

        if link.tombstone {
            retain_tombstone(flow, link, &index_a, &index_b, &mut out_links);
            continue;
        }

        let event_a = lookup(&index_a, link.event_a.as_deref());
        let event_b = lookup(&index_b, link.event_b.as_deref());

        match (link.event_a.as_ref(), link.event_b.as_ref(), event_a, event_b) {
            (Some(_), None, Some(source), _) => {
                resolve_pending(
                    flow,
                    source,
                    true,
                    link,
                    events_b,
                    &deleted_b,
                    &mut claimed_b,
                    &mut actions,
                    &mut out_links,
                );
            }
            (None, Some(_), _, Some(source)) => {
                resolve_pending(
                    flow,
                    source,
                    false,
                    link,
                    events_a,
                    &deleted_a,
                    &mut claimed_a,
                    &mut actions,
                    &mut out_links,
                );
            }
            (Some(_), None, None, _) | (None, Some(_), _, None) => {
                // In-flight create whose source disappeared before the dest existed.
            }
            (_, _, Some(a), Some(b)) => {
                let (action, synced) = sync_pair(flow, a, b, Some(link));
                if let Some(action) = action {
                    actions.push(action);
                }
                out_links.push(synced);
            }
            (_, _, None, None) => {}
            (_, _, None, Some(survivor)) => {
                on_missing(flow, true, survivor, &mut actions, &mut out_links);
            }
            (_, _, Some(survivor), None) => {
                on_missing(flow, false, survivor, &mut actions, &mut out_links);
            }
        }
    }

    let free_a = free_events(events_a, &deleted_a, &claimed_a, flow.ignore_all_day);
    let free_b = free_events(events_b, &deleted_b, &claimed_b, flow.ignore_all_day);

    let (uid_pairs, uid_blocked_a, uid_blocked_b) = unique_pairs(&free_a, &free_b, normalized_uid);
    let mut paired_a: HashSet<&str> = uid_pairs.iter().map(|(a, _)| a.id.as_str()).collect();
    let mut paired_b: HashSet<&str> = uid_pairs.iter().map(|(_, b)| b.id.as_str()).collect();

    let mut fuzzy_pairs = Vec::new();
    if !flow.busy_only {
        let fuzzy_a: Vec<&EventSnapshot> = free_a
            .iter()
            .copied()
            .filter(|event| {
                !paired_a.contains(event.id.as_str()) && !uid_blocked_a.contains(event.id.as_str())
            })
            .collect();
        let fuzzy_b: Vec<&EventSnapshot> = free_b
            .iter()
            .copied()
            .filter(|event| {
                !paired_b.contains(event.id.as_str()) && !uid_blocked_b.contains(event.id.as_str())
            })
            .collect();
        let (pairs, _, _) = unique_pairs(&fuzzy_a, &fuzzy_b, |event| Some(fuzzy_key(event)));
        for (a, b) in pairs {
            paired_a.insert(a.id.as_str());
            paired_b.insert(b.id.as_str());
            fuzzy_pairs.push((a, b));
        }
    }

    for (a, b) in uid_pairs.into_iter().chain(fuzzy_pairs) {
        let (action, synced) = sync_pair(flow, a, b, None);
        if let Some(action) = action {
            actions.push(action);
        }
        out_links.push(synced);
    }

    if creates_from_a(flow.direction) {
        for event in &free_a {
            if paired_a.contains(event.id.as_str()) {
                continue;
            }
            push_create(flow, event, true, &mut actions, &mut out_links);
        }
    }
    if creates_from_b(flow.direction) {
        for event in &free_b {
            if paired_b.contains(event.id.as_str()) {
                continue;
            }
            push_create(flow, event, false, &mut actions, &mut out_links);
        }
    }

    (actions, out_links)
}

fn as_set(ids: &[String]) -> HashSet<&str> {
    ids.iter().map(String::as_str).collect()
}

fn index_events<'a>(
    events: &'a [EventSnapshot],
    deleted: &HashSet<&str>,
) -> HashMap<&'a str, &'a EventSnapshot> {
    let mut index = HashMap::new();
    for event in events {
        if deleted.contains(event.id.as_str()) {
            continue;
        }
        index.entry(event.id.as_str()).or_insert(event);
    }
    index
}

fn lookup<'a>(
    index: &HashMap<&'a str, &'a EventSnapshot>,
    id: Option<&str>,
) -> Option<&'a EventSnapshot> {
    id.and_then(|id| index.get(id).copied())
}

fn skip_all_day_link(
    flow: &SyncFlow,
    link: &Link,
    index_a: &HashMap<&str, &EventSnapshot>,
    index_b: &HashMap<&str, &EventSnapshot>,
) -> bool {
    if !flow.ignore_all_day {
        return false;
    }
    lookup(index_a, link.event_a.as_deref()).is_some_and(|event| event.all_day)
        || lookup(index_b, link.event_b.as_deref()).is_some_and(|event| event.all_day)
}

fn retain_tombstone(
    flow: &SyncFlow,
    link: &Link,
    index_a: &HashMap<&str, &EventSnapshot>,
    index_b: &HashMap<&str, &EventSnapshot>,
    out_links: &mut Vec<Link>,
) {
    if let Some(event) = lookup(index_a, link.event_a.as_deref()) {
        out_links.push(tombstone(flow, Some(event), None));
        return;
    }
    if let Some(event) = lookup(index_b, link.event_b.as_deref()) {
        out_links.push(tombstone(flow, None, Some(event)));
    }
}

fn resolve_pending<'a>(
    flow: &SyncFlow,
    source: &'a EventSnapshot,
    source_is_a: bool,
    link: &Link,
    dest_events: &'a [EventSnapshot],
    deleted_dest: &HashSet<&str>,
    claimed_dest: &mut HashSet<&'a str>,
    actions: &mut Vec<Action>,
    out_links: &mut Vec<Link>,
) {
    match find_pending_match(source, dest_events, deleted_dest, claimed_dest, flow) {
        Some(dest) => {
            claimed_dest.insert(dest.id.as_str());
            let (a, b) = if source_is_a {
                (source, dest)
            } else {
                (dest, source)
            };
            let (action, synced) = sync_pair(flow, a, b, Some(link));
            if let Some(action) = action {
                actions.push(action);
            }
            out_links.push(synced);
        }
        None => out_links.push(link.clone()),
    }
}

fn find_pending_match<'a>(
    source: &EventSnapshot,
    dest_events: &'a [EventSnapshot],
    deleted_dest: &HashSet<&str>,
    claimed_dest: &HashSet<&str>,
    flow: &SyncFlow,
) -> Option<&'a EventSnapshot> {
    let live: Vec<&EventSnapshot> = dest_events
        .iter()
        .filter(|event| {
            !deleted_dest.contains(event.id.as_str())
                && !claimed_dest.contains(event.id.as_str())
                && !(flow.ignore_all_day && event.all_day)
        })
        .collect();

    // A copied uid is the only safe way to bind a create that has not stored a dest id yet.
    if let Some(uid) = normalized_uid(source) {
        let mut hits = live
            .iter()
            .copied()
            .filter(|event| normalized_uid(event).as_deref() == Some(uid.as_str()));
        let first = hits.next()?;
        return if hits.next().is_none() { Some(first) } else { None };
    }
    if flow.busy_only {
        return None;
    }
    let key = fuzzy_key(source);
    let mut hits = live
        .into_iter()
        .filter(|event| fuzzy_key(event) == key && normalized_uid(event).is_none());
    let first = hits.next()?;
    if hits.next().is_none() { Some(first) } else { None }
}

fn on_missing(
    flow: &SyncFlow,
    missing_is_a: bool,
    survivor: &EventSnapshot,
    actions: &mut Vec<Action>,
    out_links: &mut Vec<Link>,
) {
    if !flow.propagate_deletes {
        let link = if missing_is_a {
            tombstone(flow, None, Some(survivor))
        } else {
            tombstone(flow, Some(survivor), None)
        };
        out_links.push(link);
        return;
    }

    let source_missing = match flow.direction {
        Direction::AToB => missing_is_a,
        Direction::BToA => !missing_is_a,
        Direction::Both => true,
    };
    if source_missing {
        actions.push(delete_action(flow, survivor, !missing_is_a));
        return;
    }
    push_create(flow, survivor, !missing_is_a, actions, out_links);
}

fn tombstone(flow: &SyncFlow, a: Option<&EventSnapshot>, b: Option<&EventSnapshot>) -> Link {
    Link {
        flow_id: flow.id.clone(),
        event_a: a.map(|event| event.id.clone()),
        event_b: b.map(|event| event.id.clone()),
        hash_a: a.map(content_hash).unwrap_or_default(),
        hash_b: b.map(content_hash).unwrap_or_default(),
        tombstone: true,
    }
}

fn delete_action(flow: &SyncFlow, event: &EventSnapshot, event_is_a: bool) -> Action {
    Action::Delete {
        calendar_id: if event_is_a {
            flow.calendar_a.clone()
        } else {
            flow.calendar_b.clone()
        },
        event_id: event.id.clone(),
        title: event.title.clone(),
        start_rfc3339: event.start_rfc3339.clone(),
    }
}

fn push_create(
    flow: &SyncFlow,
    source: &EventSnapshot,
    source_is_a: bool,
    actions: &mut Vec<Action>,
    out_links: &mut Vec<Link>,
) {
    let payload = payload_from(source, flow.busy_only);
    let source_hash = content_hash(source);
    let dest_hash = hash_payload(&payload);
    actions.push(Action::Create {
        calendar_id: if source_is_a {
            flow.calendar_b.clone()
        } else {
            flow.calendar_a.clone()
        },
        source_event_id: source.id.clone(),
        payload,
    });
    out_links.push(Link {
        flow_id: flow.id.clone(),
        event_a: source_is_a.then(|| source.id.clone()),
        event_b: (!source_is_a).then(|| source.id.clone()),
        hash_a: if source_is_a { source_hash.clone() } else { dest_hash.clone() },
        hash_b: if source_is_a { dest_hash } else { source_hash },
        tombstone: false,
    });
}

fn free_events<'a>(
    events: &'a [EventSnapshot],
    deleted: &HashSet<&str>,
    claimed: &HashSet<&str>,
    ignore_all_day: bool,
) -> Vec<&'a EventSnapshot> {
    let mut seen = HashSet::new();
    events
        .iter()
        .filter(|event| {
            if deleted.contains(event.id.as_str())
                || claimed.contains(event.id.as_str())
                || (ignore_all_day && event.all_day)
            {
                return false;
            }
            seen.insert(event.id.as_str())
        })
        .collect()
}

fn creates_from_a(direction: Direction) -> bool {
    matches!(direction, Direction::AToB | Direction::Both)
}

fn creates_from_b(direction: Direction) -> bool {
    matches!(direction, Direction::BToA | Direction::Both)
}

fn unique_pairs<'a>(
    events_a: &[&'a EventSnapshot],
    events_b: &[&'a EventSnapshot],
    key_of: impl Fn(&EventSnapshot) -> Option<String>,
) -> (
    Vec<(&'a EventSnapshot, &'a EventSnapshot)>,
    HashSet<String>,
    HashSet<String>,
) {
    let mut grouped_a: HashMap<String, Vec<&EventSnapshot>> = HashMap::new();
    for event in events_a {
        if let Some(key) = key_of(event) {
            grouped_a.entry(key).or_default().push(*event);
        }
    }
    let mut grouped_b: HashMap<String, Vec<&EventSnapshot>> = HashMap::new();
    for event in events_b {
        if let Some(key) = key_of(event) {
            grouped_b.entry(key).or_default().push(*event);
        }
    }

    let mut pairs = Vec::new();
    let mut blocked_a = HashSet::new();
    let mut blocked_b = HashSet::new();
    let mut seen = HashSet::new();
    for event in events_a {
        let Some(key) = key_of(event) else {
            continue;
        };
        if !seen.insert(key.clone()) {
            continue;
        }
        let Some(group_b) = grouped_b.get(&key) else {
            continue;
        };
        let group_a = &grouped_a[&key];
        if group_a.len() == 1 && group_b.len() == 1 {
            pairs.push((group_a[0], group_b[0]));
        } else {
            for event in group_a {
                blocked_a.insert(event.id.clone());
            }
            for event in group_b {
                blocked_b.insert(event.id.clone());
            }
        }
    }
    (pairs, blocked_a, blocked_b)
}

fn normalized_uid(event: &EventSnapshot) -> Option<String> {
    event
        .external_uid
        .as_deref()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
        .map(str::to_string)
}

fn minute_key(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 16 && bytes.get(10) == Some(&b'T') {
        &value[..16]
    } else if value.len() >= 10 {
        &value[..10]
    } else {
        value
    }
}

fn fuzzy_key(event: &EventSnapshot) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        u8::from(event.all_day),
        minute_key(&event.start_rfc3339),
        minute_key(&event.end_rfc3339),
        event.title.trim().to_lowercase()
    )
}

/// `prev` is `None` the first time two events are paired. An existing link uses
/// stored hashes so an echoed write (dest hash still equal to the stored hash)
/// is not treated as a local edit.
fn sync_pair(
    flow: &SyncFlow,
    a: &EventSnapshot,
    b: &EventSnapshot,
    prev: Option<&Link>,
) -> (Option<Action>, Link) {
    let copy_from_a = match prev {
        Some(link) => {
            let changed_a = content_hash(a) != link.hash_a;
            let changed_b = content_hash(b) != link.hash_b;
            existing_copy_from_a(flow, a, b, changed_a, changed_b)
        }
        None => initial_copy_from_a(flow, a, b),
    };
    match copy_from_a {
        Some(true) => copy_onto(flow, a, b, true),
        Some(false) => copy_onto(flow, b, a, false),
        None => (
            None,
            linked(flow, &a.id, &b.id, content_hash(a), content_hash(b)),
        ),
    }
}

fn existing_copy_from_a(
    flow: &SyncFlow,
    a: &EventSnapshot,
    b: &EventSnapshot,
    changed_a: bool,
    changed_b: bool,
) -> Option<bool> {
    match flow.direction {
        Direction::AToB => (changed_a || changed_b).then_some(true),
        Direction::BToA => (changed_a || changed_b).then_some(false),
        Direction::Both => match (changed_a, changed_b) {
            (false, false) => None,
            (true, false) => Some(true),
            (false, true) => Some(false),
            (true, true) => Some(a_is_newer_or_tie(a, b)),
        },
    }
}

fn initial_copy_from_a(flow: &SyncFlow, a: &EventSnapshot, b: &EventSnapshot) -> Option<bool> {
    let b_is_image_of_a = hash_payload(&payload_from(a, flow.busy_only)) == content_hash(b);
    let a_is_image_of_b = hash_payload(&payload_from(b, flow.busy_only)) == content_hash(a);
    match flow.direction {
        Direction::AToB => (!b_is_image_of_a).then_some(true),
        Direction::BToA => (!a_is_image_of_b).then_some(false),
        Direction::Both => match (b_is_image_of_a, a_is_image_of_b) {
            (true, _) => None,
            (false, true) => None,
            (false, false) => Some(a_is_newer_or_tie(a, b)),
        },
    }
}

fn a_is_newer_or_tie(a: &EventSnapshot, b: &EventSnapshot) -> bool {
    b.last_modified_rfc3339 <= a.last_modified_rfc3339
}

fn copy_onto(
    flow: &SyncFlow,
    source: &EventSnapshot,
    dest: &EventSnapshot,
    source_is_a: bool,
) -> (Option<Action>, Link) {
    let payload = payload_from(source, flow.busy_only);
    let source_hash = content_hash(source);
    let dest_hash = hash_payload(&payload);
    let action = (dest_hash != content_hash(dest)).then(|| Action::Update {
        calendar_id: if source_is_a {
            flow.calendar_b.clone()
        } else {
            flow.calendar_a.clone()
        },
        event_id: dest.id.clone(),
        source_event_id: source.id.clone(),
        payload,
    });
    let (hash_a, hash_b) = if source_is_a {
        (source_hash, dest_hash)
    } else {
        (dest_hash, source_hash)
    };
    (action, linked(flow, &a_id(source, dest, source_is_a), &b_id(source, dest, source_is_a), hash_a, hash_b))
}

fn a_id<'a>(source: &'a EventSnapshot, dest: &'a EventSnapshot, source_is_a: bool) -> &'a str {
    if source_is_a { &source.id } else { &dest.id }
}

fn b_id<'a>(source: &'a EventSnapshot, dest: &'a EventSnapshot, source_is_a: bool) -> &'a str {
    if source_is_a { &dest.id } else { &source.id }
}

fn linked(flow: &SyncFlow, event_a: &str, event_b: &str, hash_a: String, hash_b: String) -> Link {
    Link {
        flow_id: flow.id.clone(),
        event_a: Some(event_a.to_string()),
        event_b: Some(event_b.to_string()),
        hash_a,
        hash_b,
        tombstone: false,
    }
}

fn payload_from(source: &EventSnapshot, busy_only: bool) -> WritePayload {
    if busy_only {
        WritePayload {
            title: "Busy".to_string(),
            start_rfc3339: source.start_rfc3339.clone(),
            end_rfc3339: source.end_rfc3339.clone(),
            all_day: source.all_day,
            time_zone: source.time_zone.clone(),
            location: String::new(),
            notes: String::new(),
            url: None,
            availability: Availability::Busy,
            recurrence: source.recurrence.clone(),
            external_uid: source.external_uid.clone(),
        }
    } else {
        WritePayload {
            title: source.title.clone(),
            start_rfc3339: source.start_rfc3339.clone(),
            end_rfc3339: source.end_rfc3339.clone(),
            all_day: source.all_day,
            time_zone: source.time_zone.clone(),
            location: source.location.clone(),
            notes: source.notes.clone(),
            url: source.url.clone(),
            availability: source.availability,
            recurrence: source.recurrence.clone(),
            external_uid: source.external_uid.clone(),
        }
    }
}

fn hash_payload(payload: &WritePayload) -> String {
    content_hash(&EventSnapshot {
        id: String::new(),
        external_uid: payload.external_uid.clone(),
        calendar_id: String::new(),
        title: payload.title.clone(),
        start_rfc3339: payload.start_rfc3339.clone(),
        end_rfc3339: payload.end_rfc3339.clone(),
        all_day: payload.all_day,
        time_zone: payload.time_zone.clone(),
        location: payload.location.clone(),
        notes: payload.notes.clone(),
        url: payload.url.clone(),
        availability: payload.availability,
        recurrence: payload.recurrence.clone(),
        last_modified_rfc3339: String::new(),
    })
}
