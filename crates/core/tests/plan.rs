use flock_core::{
    content_hash, event_to_ics, parse_ics, plan, Action, Availability, Direction, EventSnapshot,
    Freq, Link, Recurrence, SyncFlow, WritePayload,
};

fn flow(direction: Direction) -> SyncFlow {
    SyncFlow {
        id: "flow".into(),
        name: "mirror".into(),
        calendar_a: "cal-a".into(),
        calendar_b: "cal-b".into(),
        direction,
        busy_only: false,
        propagate_deletes: true,
        ignore_all_day: false,
        interval_minutes: 15,
        enabled: true,
    }
}

fn ev(id: &str, title: &str, start: &str, end: &str) -> EventSnapshot {
    EventSnapshot {
        id: id.into(),
        external_uid: None,
        calendar_id: String::new(),
        title: title.into(),
        start_rfc3339: start.into(),
        end_rfc3339: end.into(),
        all_day: false,
        time_zone: "UTC".into(),
        location: String::new(),
        notes: String::new(),
        url: None,
        availability: Availability::Busy,
        recurrence: None,
        last_modified_rfc3339: "2024-01-01T00:00:00Z".into(),
    }
}

fn link_of(a: &EventSnapshot, b: &EventSnapshot) -> Link {
    Link {
        flow_id: "flow".into(),
        event_a: Some(a.id.clone()),
        event_b: Some(b.id.clone()),
        hash_a: content_hash(a),
        hash_b: content_hash(b),
        tombstone: false,
    }
}

fn creates(actions: &[Action]) -> Vec<&Action> {
    actions
        .iter()
        .filter(|action| matches!(action, Action::Create { .. }))
        .collect()
}

fn updates(actions: &[Action]) -> Vec<&Action> {
    actions
        .iter()
        .filter(|action| matches!(action, Action::Update { .. }))
        .collect()
}

#[test]
fn uid_match_links_without_duplicating() {
    let mut a = ev("a1", "Standup", "2024-05-06T15:00:00Z", "2024-05-06T15:30:00Z");
    let mut b = ev("b1", "Standup", "2024-05-06T15:00:00Z", "2024-05-06T15:30:00Z");
    a.external_uid = Some("uid-shared".into());
    b.external_uid = Some("uid-shared".into());
    b.title = "Different local title".into();

    let (actions, links) = plan(&flow(Direction::AToB), &[a.clone()], &[b.clone()], &[], &[], &[]);

    assert!(creates(&actions).is_empty(), "uid match must not create a copy");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].event_a.as_deref(), Some("a1"));
    assert_eq!(links[0].event_b.as_deref(), Some("b1"));
    assert!(!links[0].tombstone);
    assert!(
        updates(&actions).iter().all(|action| matches!(
            action,
            Action::Update { calendar_id, .. } if calendar_id == "cal-b"
        )),
        "a one-way link may update B but must not invent another event"
    );
}

#[test]
fn title_and_time_match_links_once() {
    let a = ev("a1", "Standup", "2024-05-06T15:00:01Z", "2024-05-06T15:30:40Z");
    let mut b = ev("b1", " standup ", "2024-05-06T15:00:59Z", "2024-05-06T15:30:01Z");
    b.external_uid = Some("   ".into());

    let (actions, links) = plan(&flow(Direction::Both), &[a.clone()], &[b.clone()], &[], &[], &[]);

    assert!(creates(&actions).is_empty());
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].event_a.as_deref(), Some("a1"));
    assert_eq!(links[0].event_b.as_deref(), Some("b1"));
}

#[test]
fn ambiguous_matches_do_not_link() {
    let a = ev("a1", "Meet", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    let b1 = ev("b1", "meet", "2024-05-06T15:00:10Z", "2024-05-06T16:00:10Z");
    let b2 = ev("b2", " Meet ", "2024-05-06T15:00:20Z", "2024-05-06T16:00:20Z");

    let (actions, links) = plan(
        &flow(Direction::AToB),
        &[a.clone()],
        &[b1.clone(), b2.clone()],
        &[],
        &[],
        &[],
    );

    assert!(
        links.iter().all(|link| link.event_b.is_none()),
        "ambiguous candidates must not be linked"
    );
    assert_eq!(creates(&actions).len(), 1);
    match &creates(&actions)[0] {
        Action::Create {
            calendar_id,
            source_event_id,
            payload,
        } => {
            assert_eq!(calendar_id, "cal-b");
            assert_eq!(source_event_id, "a1");
            assert_eq!(payload.title, "Meet");
        }
        _ => unreachable!(),
    }
}

#[test]
fn one_way_creates_on_b_and_does_not_copy_b_only_edit() {
    let mut flow = flow(Direction::AToB);
    flow.propagate_deletes = false;

    let fresh = ev("a-new", "From A", "2024-05-06T10:00:00Z", "2024-05-06T11:00:00Z");
    let mut fresh = fresh;
    fresh.external_uid = Some("uid-new".into());

    let only_b = ev("b-only", "From B", "2024-05-07T10:00:00Z", "2024-05-07T11:00:00Z");

    let source = ev("a-linked", "Plan", "2024-05-08T10:00:00Z", "2024-05-08T11:00:00Z");
    let mut edited = ev("b-linked", "Plan", "2024-05-08T10:00:00Z", "2024-05-08T11:00:00Z");
    let stored = link_of(&source, &edited);
    edited.title = "Plan edited on B".into();
    edited.notes = "local notes".into();

    let (actions, links) = plan(
        &flow,
        &[fresh.clone(), source.clone()],
        &[only_b.clone(), edited.clone()],
        &[],
        &[],
        &[stored],
    );

    assert!(
        actions.iter().all(|action| match action {
            Action::Create { calendar_id, .. } | Action::Update { calendar_id, .. } => {
                calendar_id == "cal-b"
            }
            Action::Delete { calendar_id, .. } => calendar_id == "cal-b",
        }),
        "B-only edits must not be written back to A"
    );
    let created: Vec<_> = creates(&actions);
    assert_eq!(created.len(), 1);
    match created[0] {
        Action::Create {
            source_event_id,
            payload,
            ..
        } => {
            assert_eq!(source_event_id, "a-new");
            assert_eq!(payload.external_uid.as_deref(), Some("uid-new"));
            assert_eq!(payload.title, "From A");
        }
        _ => unreachable!(),
    }
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Update { event_id, payload, .. }
            if event_id == "b-linked" && payload.title == "Plan" && payload.notes.is_empty()
    )));
    assert!(links.iter().any(|link| link.event_b.as_deref() == Some("b-linked")));
    assert!(
        !links.iter().any(|link| {
            link.event_a.as_deref() == Some("b-only") || link.event_b.as_deref() == Some("b-only")
        }),
        "a B-only event must not be linked back onto A"
    );
}

#[test]
fn two_way_applies_the_newer_side() {
    let mut a = ev("a1", "Version A", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    let mut b = ev("b1", "Version B", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    a.last_modified_rfc3339 = "2024-01-01T00:00:00Z".into();
    b.last_modified_rfc3339 = "2024-06-01T00:00:00Z".into();
    let stale = Link {
        flow_id: "flow".into(),
        event_a: Some(a.id.clone()),
        event_b: Some(b.id.clone()),
        hash_a: "stale-a".into(),
        hash_b: "stale-b".into(),
        tombstone: false,
    };

    let (actions, links) = plan(
        &flow(Direction::Both),
        &[a.clone()],
        &[b.clone()],
        &[],
        &[],
        &[stale.clone()],
    );
    assert_eq!(actions.len(), 1);
    match &actions[0] {
        Action::Update {
            calendar_id,
            event_id,
            source_event_id,
            payload,
        } => {
            assert_eq!(calendar_id, "cal-a");
            assert_eq!(event_id, "a1");
            assert_eq!(source_event_id, "b1");
            assert_eq!(payload.title, "Version B");
        }
        other => panic!("expected update from newer B, got {other:?}"),
    }
    assert_eq!(links[0].hash_b, content_hash(&b));

    a.last_modified_rfc3339 = "2024-06-01T00:00:00Z".into();
    b.last_modified_rfc3339 = "2024-06-01T00:00:00Z".into();
    let (actions, _) = plan(
        &flow(Direction::Both),
        &[a.clone()],
        &[b.clone()],
        &[],
        &[],
        &[stale],
    );
    match &actions[0] {
        Action::Update {
            calendar_id,
            event_id,
            payload,
            ..
        } => {
            assert_eq!(calendar_id, "cal-b");
            assert_eq!(event_id, "b1");
            assert_eq!(payload.title, "Version A");
        }
        other => panic!("tie must prefer A, got {other:?}"),
    }
}

#[test]
fn echo_when_destination_hash_matches_stored_has_no_actions() {
    let a = ev("a1", "Standup", "2024-05-06T15:00:00Z", "2024-05-06T15:30:00Z");
    let b = ev("b1", "Standup", "2024-05-06T15:00:00Z", "2024-05-06T15:30:00Z");
    let stored = link_of(&a, &b);

    let (actions, links) = plan(
        &flow(Direction::AToB),
        &[a.clone()],
        &[b.clone()],
        &[],
        &[],
        &[stored],
    );

    assert!(actions.is_empty());
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].hash_a, content_hash(&a));
    assert_eq!(links[0].hash_b, content_hash(&b));
    assert_eq!(links[0].event_a.as_deref(), Some("a1"));
    assert_eq!(links[0].event_b.as_deref(), Some("b1"));
}

#[test]
fn busy_only_strips_private_fields_and_hashes_the_busy_view() {
    let mut flow = flow(Direction::AToB);
    flow.busy_only = true;
    let mut a = ev("a1", "Dentist", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    a.location = "Office".into();
    a.notes = "bring xrays".into();
    a.url = Some("https://example.com/secret".into());
    a.availability = Availability::Free;
    a.external_uid = Some("uid-dentist".into());
    a.recurrence = Some(Recurrence {
        freq: Freq::Weekly,
        interval: 1,
        days_of_week: vec![0],
        until: None,
        count: None,
    });

    let (actions, links) = plan(&flow, &[a.clone()], &[], &[], &[], &[]);
    assert_eq!(actions.len(), 1);
    let payload = match &actions[0] {
        Action::Create {
            calendar_id,
            source_event_id,
            payload,
        } => {
            assert_eq!(calendar_id, "cal-b");
            assert_eq!(source_event_id, "a1");
            payload
        }
        other => panic!("expected create, got {other:?}"),
    };
    assert_eq!(payload.title, "Busy");
    assert_eq!(payload.location, "");
    assert_eq!(payload.notes, "");
    assert_eq!(payload.url, None);
    assert_eq!(payload.availability, Availability::Busy);
    assert_eq!(payload.start_rfc3339, a.start_rfc3339);
    assert_eq!(payload.end_rfc3339, a.end_rfc3339);
    assert_eq!(payload.all_day, a.all_day);
    assert_eq!(payload.time_zone, a.time_zone);
    assert_eq!(payload.recurrence, a.recurrence);
    assert_eq!(payload.external_uid.as_deref(), Some("uid-dentist"));

    let mut busy = a.clone();
    busy.title = "Busy".into();
    busy.location.clear();
    busy.notes.clear();
    busy.url = None;
    busy.availability = Availability::Busy;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].hash_a, content_hash(&a));
    assert_eq!(links[0].hash_b, content_hash(&busy));
    assert_eq!(links[0].event_b, None);

    busy.id = "b-written".into();
    let (actions, links) = plan(&flow, &[a.clone()], &[busy.clone()], &[], &[], &links);
    assert!(actions.is_empty(), "echo of the busy write must not write again");
    assert_eq!(links[0].event_a.as_deref(), Some("a1"));
    assert_eq!(links[0].event_b.as_deref(), Some("b-written"));
    assert_eq!(links[0].hash_b, content_hash(&busy));
}

#[test]
fn delete_propagation_removes_the_other_side() {
    let survivor = ev("b1", "Gone", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    let source = ev("a1", "Gone", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    let stored = link_of(&source, &survivor);

    let (actions, links) = plan(
        &flow(Direction::AToB),
        &[],
        &[survivor.clone()],
        &["a1".into()],
        &[],
        &[stored],
    );

    assert!(links.is_empty());
    assert_eq!(actions.len(), 1);
    match &actions[0] {
        Action::Delete {
            calendar_id,
            event_id,
            title,
            start_rfc3339,
        } => {
            assert_eq!(calendar_id, "cal-b");
            assert_eq!(event_id, "b1");
            assert_eq!(title, "Gone");
            assert_eq!(start_rfc3339, &survivor.start_rfc3339);
        }
        other => panic!("expected delete, got {other:?}"),
    }
}

#[test]
fn propagate_deletes_off_tombstones_instead_of_recreating() {
    let mut flow = flow(Direction::Both);
    flow.propagate_deletes = false;
    let survivor = ev("b1", "Keep me", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    let source = ev("a1", "Keep me", "2024-05-06T15:00:00Z", "2024-05-06T16:00:00Z");
    let stored = link_of(&source, &survivor);

    let (actions, links) = plan(&flow, &[], &[survivor.clone()], &[], &[], &[stored]);
    assert!(actions.is_empty());
    assert_eq!(links.len(), 1);
    assert!(links[0].tombstone);
    assert_eq!(links[0].event_a, None);
    assert_eq!(links[0].event_b.as_deref(), Some("b1"));

    let (actions, links) = plan(&flow, &[], &[survivor.clone()], &[], &[], &links);
    assert!(actions.is_empty(), "tombstone must not recreate the missing side");
    assert_eq!(links.len(), 1);
    assert!(links[0].tombstone);
    assert_eq!(links[0].event_a, None);
    assert_eq!(links[0].event_b.as_deref(), Some("b1"));
}

#[test]
fn ignore_all_day_skips_creates_updates_and_deletes() {
    let mut flow = flow(Direction::AToB);
    flow.ignore_all_day = true;

    let mut all_day = ev("a-day", "Holiday", "2024-05-06", "2024-05-07");
    all_day.all_day = true;
    let mut linked_all_day_a = ev("a-linked-day", "Offsite", "2024-05-08", "2024-05-09");
    linked_all_day_a.all_day = true;
    let mut linked_all_day_b = ev("b-linked-day", "Offsite changed", "2024-05-08", "2024-05-09");
    linked_all_day_b.all_day = true;
    let stored = Link {
        flow_id: "flow".into(),
        event_a: Some(linked_all_day_a.id.clone()),
        event_b: Some(linked_all_day_b.id.clone()),
        hash_a: "old".into(),
        hash_b: "old".into(),
        tombstone: false,
    };
    let timed = ev("a-timed", "Standup", "2024-05-06T15:00:00Z", "2024-05-06T15:30:00Z");

    let (actions, links) = plan(
        &flow,
        &[all_day.clone(), linked_all_day_a.clone(), timed.clone()],
        &[linked_all_day_b.clone()],
        &[],
        &[],
        &[stored],
    );

    assert_eq!(creates(&actions).len(), 1);
    match &creates(&actions)[0] {
        Action::Create { source_event_id, .. } => assert_eq!(source_event_id, "a-timed"),
        _ => unreachable!(),
    }
    assert!(updates(&actions).is_empty());
    assert!(actions.iter().all(|action| !matches!(action, Action::Delete { .. })));
    assert!(links.iter().any(|link| {
        link.event_a.as_deref() == Some("a-linked-day")
            && link.event_b.as_deref() == Some("b-linked-day")
    }));
    assert!(!links.iter().any(|link| link.event_a.as_deref() == Some("a-day")));
}

#[test]
fn ics_round_trip_timed_event_and_weekly_rrule() {
    let simple = WritePayload {
        title: "Lunch".into(),
        start_rfc3339: "2024-05-06T15:04:00Z".into(),
        end_rfc3339: "2024-05-06T16:04:00Z".into(),
        all_day: false,
        time_zone: "UTC".into(),
        location: "Cafe".into(),
        notes: "window seat".into(),
        url: None,
        availability: Availability::Busy,
        recurrence: None,
        external_uid: None,
    };
    let simple_ics = event_to_ics("lunch-1", &simple);
    assert!(simple_ics.contains("BEGIN:VCALENDAR"));
    assert!(simple_ics.contains("BEGIN:VEVENT"));
    let parsed = parse_ics(&simple_ics, "cal-1");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].title, "Lunch");
    assert!(parsed[0].start_rfc3339.starts_with("2024-05-06T15:04"));
    assert_eq!(parsed[0].id, "lunch-1");
    assert_eq!(parsed[0].external_uid.as_deref(), Some("lunch-1"));
    assert_eq!(parsed[0].calendar_id, "cal-1");
    assert!(parsed[0].recurrence.is_none());

    let weekly = WritePayload {
        title: "Standup".into(),
        start_rfc3339: "2024-05-06T15:04:00Z".into(),
        end_rfc3339: "2024-05-06T15:34:00Z".into(),
        all_day: false,
        time_zone: "UTC".into(),
        location: String::new(),
        notes: String::new(),
        url: None,
        availability: Availability::Busy,
        recurrence: Some(Recurrence {
            freq: Freq::Weekly,
            interval: 1,
            days_of_week: vec![0, 2],
            until: None,
            count: Some(8),
        }),
        external_uid: Some("standup-uid".into()),
    };
    let parsed = parse_ics(&event_to_ics("standup-uid", &weekly), "cal-9");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].title, "Standup");
    assert!(parsed[0].start_rfc3339.starts_with("2024-05-06T15:04"));
    let rule = parsed[0].recurrence.as_ref().expect("weekly rule");
    assert_eq!(rule.freq, Freq::Weekly);
    assert_eq!(rule.days_of_week, vec![0, 2]);
    assert_eq!(rule.count, Some(8));
}
