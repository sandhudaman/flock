use crate::model::{Availability, EventSnapshot, Freq, Recurrence, WritePayload};
use icalendar::{
    Calendar, CalendarDateTime, Component, DatePerhapsTime, Event, EventLike, Property,
};
use std::str::FromStr;

pub fn parse_ics(body: &str, calendar_id: &str) -> Vec<EventSnapshot> {
    let Ok(calendar) = Calendar::from_str(body) else {
        return Vec::new();
    };
    calendar
        .events()
        .filter_map(|event| event_from_vevent(event, calendar_id))
        .collect()
}

pub fn event_to_ics(uid: &str, payload: &WritePayload) -> String {
    let mut event = Event::new();
    event.uid(uid);
    event.summary(&payload.title);
    if !payload.location.is_empty() {
        event.location(&payload.location);
    }
    if !payload.notes.is_empty() {
        event.description(&payload.notes);
    }
    if let Some(url) = payload.url.as_deref().filter(|url| !url.is_empty()) {
        event.url(url);
    }
    write_bound(&mut event, "DTSTART", &payload.start_rfc3339, &payload.time_zone, payload.all_day);
    write_bound(&mut event, "DTEND", &payload.end_rfc3339, &payload.time_zone, payload.all_day);
    event.add_property(
        "TRANSP",
        match payload.availability {
            Availability::Free => "TRANSPARENT",
            Availability::Busy | Availability::Tentative => "OPAQUE",
        },
    );
    if let Some(recurrence) = &payload.recurrence {
        event.add_property("RRULE", recurrence_to_rrule(recurrence));
    }
    Calendar::new().push(event.done()).done().to_string()
}

fn event_from_vevent(event: &Event, calendar_id: &str) -> Option<EventSnapshot> {
    let uid = event.get_uid().map(str::trim).filter(|uid| !uid.is_empty())?;
    let start = event.get_start()?;
    let (start_rfc3339, all_day, time_zone) = format_when(&start);
    let (end_rfc3339, _, _) = event
        .get_end()
        .map(|end| format_when(&end))
        .unwrap_or_else(|| (start_rfc3339.clone(), all_day, time_zone.clone()));
    let last_modified_rfc3339 = event
        .get_last_modified()
        .or_else(|| event.get_timestamp())
        .map(|stamp| stamp.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| start_rfc3339.clone());
    Some(EventSnapshot {
        id: uid.to_string(),
        external_uid: Some(uid.to_string()),
        calendar_id: calendar_id.to_string(),
        title: event.get_summary().unwrap_or("").to_string(),
        start_rfc3339,
        end_rfc3339,
        all_day,
        time_zone,
        location: event.get_location().unwrap_or("").to_string(),
        notes: event.get_description().unwrap_or("").to_string(),
        url: event
            .get_url()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string),
        availability: match property(event, "TRANSP").map(|value| value.to_ascii_uppercase()) {
            Some(value) if value == "TRANSPARENT" => Availability::Free,
            _ => Availability::Busy,
        },
        recurrence: property(event, "RRULE").and_then(|rule| parse_rrule(rule)),
        last_modified_rfc3339,
    })
}

fn property<'a>(event: &'a Event, key: &str) -> Option<&'a str> {
    if let Some(value) = event.property_value(key) {
        return Some(value);
    }
    event
        .multi_properties()
        .get(key)
        .and_then(|values| values.first())
        .map(|property| property.value())
}

fn format_when(when: &DatePerhapsTime) -> (String, bool, String) {
    match when {
        DatePerhapsTime::Date(date) => (date.format("%Y-%m-%d").to_string(), true, String::new()),
        DatePerhapsTime::DateTime(CalendarDateTime::Utc(utc)) => (
            utc.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            false,
            "UTC".to_string(),
        ),
        DatePerhapsTime::DateTime(CalendarDateTime::Floating(naive)) => (
            naive.format("%Y-%m-%dT%H:%M:%S").to_string(),
            false,
            String::new(),
        ),
        DatePerhapsTime::DateTime(CalendarDateTime::WithTimezone { date_time, tzid }) => (
            date_time.format("%Y-%m-%dT%H:%M:%S").to_string(),
            false,
            tzid.clone(),
        ),
    }
}

fn write_bound(event: &mut Event, key: &str, value: &str, time_zone: &str, all_day: bool) {
    let Some((basic, kind)) = split_timestamp(value, all_day) else {
        event.add_property(key, value);
        return;
    };
    match kind {
        TimeKind::Date => {
            event.append_property(
                Property::new(key, basic)
                    .add_parameter("VALUE", "DATE")
                    .done(),
            );
        }
        TimeKind::Zulu => apply_datetime(event, key, &format!("{basic}Z"), time_zone),
        TimeKind::Wall => apply_datetime(event, key, &basic, time_zone),
    }
}

fn apply_datetime(event: &mut Event, key: &str, basic: &str, time_zone: &str) {
    let Ok(parsed) = CalendarDateTime::from_str(basic) else {
        event.add_property(key, basic);
        return;
    };
    let when = match parsed {
        CalendarDateTime::Floating(date_time) if real_tz(time_zone) => {
            CalendarDateTime::WithTimezone {
                date_time,
                tzid: time_zone.to_string(),
            }
        }
        other => other,
    };
    if key.eq_ignore_ascii_case("DTEND") {
        event.ends(when);
    } else {
        event.starts(when);
    }
}

enum TimeKind {
    Date,
    Zulu,
    Wall,
}

fn split_timestamp(value: &str, all_day: bool) -> Option<(String, TimeKind)> {
    let value = value.trim();
    if value.len() < 10 || value.as_bytes().get(4) != Some(&b'-') || value.as_bytes().get(7) != Some(&b'-')
    {
        return None;
    }
    let ymd = format!("{}{}{}", &value[0..4], &value[5..7], &value[8..10]);
    if all_day || value.len() == 10 {
        return Some((ymd, TimeKind::Date));
    }
    let bytes = value.as_bytes();
    if bytes.get(10) != Some(&b'T') || value.len() < 19 || bytes.get(13) != Some(&b':') || bytes.get(16) != Some(&b':')
    {
        return Some((ymd, TimeKind::Date));
    }
    let basic = format!(
        "{ymd}T{}{}{}",
        &value[11..13],
        &value[14..16],
        &value[17..19]
    );
    let tail = strip_fraction(&value[19..]);
    if tail.is_empty() {
        return Some((basic, TimeKind::Wall));
    }
    if tail.eq_ignore_ascii_case("Z") || tail == "+00:00" || tail == "-00:00" || tail == "+0000" || tail == "-0000"
    {
        return Some((basic, TimeKind::Zulu));
    }
    Some((basic, TimeKind::Wall))
}

fn strip_fraction(tail: &str) -> &str {
    if !tail.starts_with('.') && !tail.starts_with(',') {
        return tail;
    }
    let digits = tail[1..]
        .find(|ch: char| !ch.is_ascii_digit())
        .map(|index| index + 1)
        .unwrap_or(tail.len());
    &tail[digits..]
}

fn real_tz(time_zone: &str) -> bool {
    let tz = time_zone.trim();
    !tz.is_empty() && !tz.eq_ignore_ascii_case("UTC") && tz != "Etc/UTC" && tz != "Z"
}

fn recurrence_to_rrule(recurrence: &Recurrence) -> String {
    let freq = match recurrence.freq {
        Freq::Daily => "DAILY",
        Freq::Weekly => "WEEKLY",
        Freq::Monthly => "MONTHLY",
        Freq::Yearly => "YEARLY",
    };
    let mut parts = vec![format!("FREQ={freq}")];
    if recurrence.interval > 1 {
        parts.push(format!("INTERVAL={}", recurrence.interval));
    }
    if !recurrence.days_of_week.is_empty() {
        let days: Vec<&str> = recurrence
            .days_of_week
            .iter()
            .filter_map(|day| byday_token(*day))
            .collect();
        if !days.is_empty() {
            parts.push(format!("BYDAY={}", days.join(",")));
        }
    }
    if let Some(count) = recurrence.count {
        parts.push(format!("COUNT={count}"));
    }
    if let Some(until) = recurrence.until.as_deref() {
        parts.push(format!("UNTIL={}", format_until(until)));
    }
    parts.join(";")
}

fn byday_token(day: u8) -> Option<&'static str> {
    Some(match day {
        0 => "MO",
        1 => "TU",
        2 => "WE",
        3 => "TH",
        4 => "FR",
        5 => "SA",
        6 => "SU",
        _ => return None,
    })
}

fn format_until(value: &str) -> String {
    match split_timestamp(value, false) {
        Some((basic, TimeKind::Date)) => basic,
        Some((basic, TimeKind::Zulu)) => format!("{basic}Z"),
        Some((basic, TimeKind::Wall)) => basic,
        None => value.to_string(),
    }
}

fn parse_rrule(raw: &str) -> Option<Recurrence> {
    let mut freq = None;
    let mut interval = 1u32;
    let mut days_of_week = Vec::new();
    let mut until = None;
    let mut count = None;
    for part in raw.split(';') {
        let (key, value) = part.split_once('=')?;
        match key.trim().to_ascii_uppercase().as_str() {
            "FREQ" => freq = parse_freq(value),
            "INTERVAL" => {
                if let Ok(parsed) = value.trim().parse::<u32>() {
                    if parsed > 0 {
                        interval = parsed;
                    }
                }
            }
            "BYDAY" => {
                for token in value.split(',') {
                    if let Some(day) = parse_byday(token) {
                        days_of_week.push(day);
                    }
                }
            }
            "COUNT" => count = value.trim().parse().ok(),
            "UNTIL" => until = Some(normalize_until(value.trim())),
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

fn parse_freq(value: &str) -> Option<Freq> {
    Some(match value.trim().to_ascii_uppercase().as_str() {
        "DAILY" => Freq::Daily,
        "WEEKLY" => Freq::Weekly,
        "MONTHLY" => Freq::Monthly,
        "YEARLY" => Freq::Yearly,
        _ => return None,
    })
}

fn parse_byday(token: &str) -> Option<u8> {
    let token = token.trim().to_ascii_uppercase();
    let day = token
        .chars()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    Some(match day.as_str() {
        "MO" => 0,
        "TU" => 1,
        "WE" => 2,
        "TH" => 3,
        "FR" => 4,
        "SA" => 5,
        "SU" => 6,
        _ => return None,
    })
}

fn normalize_until(value: &str) -> String {
    let digits: String = value.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.len() >= 14 && value.to_ascii_uppercase().ends_with('Z') {
        return format!(
            "{}-{}-{}T{}:{}:{}Z",
            &digits[0..4],
            &digits[4..6],
            &digits[6..8],
            &digits[8..10],
            &digits[10..12],
            &digits[12..14]
        );
    }
    if digits.len() == 8 && !value.contains('T') {
        return format!("{}-{}-{}", &digits[0..4], &digits[4..6], &digits[6..8]);
    }
    if digits.len() >= 14 && !value.contains('-') {
        return format!(
            "{}-{}-{}T{}:{}:{}",
            &digits[0..4],
            &digits[4..6],
            &digits[6..8],
            &digits[8..10],
            &digits[10..12],
            &digits[12..14]
        );
    }
    value.to_string()
}
