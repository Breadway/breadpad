use crate::types::{ClassificationResult, NoteType, RecurrenceRule};
use crate::util::local_naive_to_utc;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveTime, Timelike, Utc, Weekday};
use regex::Regex;
use std::sync::OnceLock;

struct Patterns {
    absolute_datetime: Regex,
    at_time: Regex,
    in_duration: Regex,
    in_duration_word: Regex,
    tomorrow: Regex,
    weekday: Regex,
    in_days: Regex,
    today: Regex,
    later_half: Regex,
    tonight: Regex,
    every_weekdays: Regex,
    every_weekday: Regex,
    every_week: Regex,
    every_day: Regex,
    morning_evening: Regex,
}

static PATTERNS: OnceLock<Patterns> = OnceLock::new();

fn patterns() -> &'static Patterns {
    PATTERNS.get_or_init(|| Patterns {
        // Absolute local stamps, matching the editor's display format:
        // "2026-11-08 09:00" or "2026-11-08T09:00".
        absolute_datetime: Regex::new(
            r"(?i)\b(\d{4})-(\d{2})-(\d{2})(?:[ t](\d{1,2}):(\d{2}))?\b",
        )
        .unwrap(),
        // Only hours and minutes that a clock has.
        at_time: Regex::new(
            r"(?i)\bat\s+([01]?\d|2[0-3])(?::([0-5]\d))?\s*(am|pm)?\b(?:[^:\d]|:\D|$)",
        )
        .unwrap(),
        in_duration: Regex::new(r"(?i)\bin\s+(\d+)\s+(second|minute|hour|day|week)s?").unwrap(),
        // Word-form durations: "in an hour", "in a couple of hours", "in half an hour"
        in_duration_word: Regex::new(
            r"(?i)\bin\s+(?:an?\s+hour|a\s+couple\s+of\s+hours?|a\s+few\s+hours?|half\s+an?\s+hour|an?\s+minutes?|a\s+couple\s+of\s+minutes?)"
        ).unwrap(),
        tomorrow: Regex::new(r"(?i)\btomorrow(?:\s+morning|\s+evening|\s+afternoon)?").unwrap(),
        // Only full names: "sun" and "sat" are ordinary words. The first group
        // is there to leave out days that are not meant as a date.
        weekday: Regex::new(r"(?i)\b(?:(last|every|since|for|from|until|before|after|of|the)\s+|(?:on|next|this)\s+)?(monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b").unwrap(),
        in_days: Regex::new(r"(?i)\bin\s+(\d{1,4})\s+(day|week)s?\b").unwrap(),
        today: Regex::new(r"(?i)\btoday\b").unwrap(),
        later_half: Regex::new(r"(?i)\b(?:tonight|evening|afternoon)\b").unwrap(),
        // "tonight" or "this evening": maps to a fixed 21:00 anchor
        tonight: Regex::new(r"(?i)\b(?:tonight|this\s+evening)\b").unwrap(),
        // "every weekday [at H:MM|morning|afternoon|evening]" → Mon–Fri RRULE
        every_weekdays: Regex::new(
            r"(?i)\bevery\s+weekday(?:\s+(?:at\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?|(morning|afternoon|evening)))?"
        ).unwrap(),
        every_weekday: Regex::new(r"(?i)\bevery\s+(monday|tuesday|wednesday|thursday|friday|saturday|sunday)(?:\s+at\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?)?").unwrap(),
        // \bweek\b prevents "weekday" from being matched here
        every_week: Regex::new(r"(?i)\bevery\s+week\b(?:\s+at\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?)?").unwrap(),
        every_day: Regex::new(r"(?i)\bevery\s+day(?:\s+at\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?)?").unwrap(),
        // Strips stray time-of-day words after a time has been extracted.
        // Handles compound forms ("this morning") before bare words to avoid partial matches.
        morning_evening: Regex::new(
            r"(?i)\b(?:this\s+(?:morning|evening|afternoon|night)|tonight|morning|evening|afternoon|night)\b"
        ).unwrap(),
    })
}

fn parse_time_of_day(hour: &str, min: Option<&str>, ampm: Option<&str>) -> NaiveTime {
    let mut h: u32 = hour.parse().unwrap_or(9);
    let m: u32 = min.and_then(|s| s.parse().ok()).unwrap_or(0);
    if let Some(ap) = ampm {
        if ap.eq_ignore_ascii_case("pm") && h < 12 {
            h += 12;
        } else if ap.eq_ignore_ascii_case("am") && h == 12 {
            h = 0;
        }
    }
    NaiveTime::from_hms_opt(h, m, 0).unwrap_or(NaiveTime::from_hms_opt(9, 0, 0).unwrap())
}

fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let mut parts = s.split(':');
    let h: u32 = parts.next()?.trim().parse().ok()?;
    let m: u32 = parts.next()?.trim().parse().ok()?;
    NaiveTime::from_hms_opt(h, m, 0)
}

/// Parse an absolute local stamp from the editor's Time field. Captures are the
/// `absolute_datetime` groups: year, month, day, optional hour, optional minute.
fn parse_absolute_datetime(
    caps: &regex::Captures<'_>,
    fallback_time: NaiveTime,
) -> Option<DateTime<Utc>> {
    let year: i32 = caps.get(1)?.as_str().parse().ok()?;
    let month: u32 = caps.get(2)?.as_str().parse().ok()?;
    let day: u32 = caps.get(3)?.as_str().parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = match (caps.get(4), caps.get(5)) {
        (Some(hour), Some(minute)) => NaiveTime::from_hms_opt(
            hour.as_str().parse().ok()?,
            minute.as_str().parse().ok()?,
            0,
        )?,
        _ => fallback_time,
    };
    Some(local_naive_to_utc(date.and_time(time)))
}

/// Friendly Repeat choices exposed by the editor. The raw RRULE stays the
/// storage format; these are just the named shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatPreset {
    None,
    Daily,
    Weekly,
    Monthly,
    Weekdays,
}

impl RepeatPreset {
    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Some(Self::None),
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            "weekdays" => Some(Self::Weekdays),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Weekdays => "weekdays",
        }
    }
}

/// Build the RRULE an editor preset stores. The anchor day and clock time come
/// from `time_text` when it resolves (so Weekly repeats on the weekday the note
/// is actually due, and Monthly on its day-of-month); otherwise they fall back
/// to today and the configured default morning.
pub fn preset_rrule(preset: &str, time_text: &str, default_morning: &str) -> Option<String> {
    let preset = RepeatPreset::from_key(preset)?;
    if preset == RepeatPreset::None {
        return Some(String::new());
    }

    let anchor = if time_text.trim().is_empty() {
        None
    } else {
        parse_time_input(time_text, default_morning)
    };
    let local_anchor: DateTime<Local> = anchor.map(Into::into).unwrap_or_else(Local::now);
    let fallback_time =
        parse_hhmm(default_morning).unwrap_or_else(|| NaiveTime::from_hms_opt(8, 0, 0).unwrap());
    let time = anchor
        .map(|t| {
            let local: DateTime<Local> = t.into();
            NaiveTime::from_hms_opt(local.hour(), local.minute(), 0).unwrap_or(fallback_time)
        })
        .unwrap_or(fallback_time);
    let hour = time.hour();
    let minute = time.minute();

    let rule = match preset {
        RepeatPreset::Daily => {
            format!("RRULE:FREQ=DAILY;BYHOUR={hour};BYMINUTE={minute};BYSECOND=0")
        }
        RepeatPreset::Weekly => format!(
            "RRULE:FREQ=WEEKLY;BYDAY={};BYHOUR={hour};BYMINUTE={minute};BYSECOND=0",
            rrule_weekday(local_anchor.weekday())
        ),
        RepeatPreset::Monthly => format!(
            "RRULE:FREQ=MONTHLY;BYMONTHDAY={};BYHOUR={hour};BYMINUTE={minute};BYSECOND=0",
            local_anchor.day()
        ),
        RepeatPreset::Weekdays => format!(
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR={hour};BYMINUTE={minute};BYSECOND=0"
        ),
        RepeatPreset::None => String::new(),
    };
    Some(rule)
}

fn weekday_from_str(s: &str) -> Weekday {
    match s.to_lowercase().as_str() {
        "monday" => Weekday::Mon,
        "tuesday" => Weekday::Tue,
        "wednesday" => Weekday::Wed,
        "thursday" => Weekday::Thu,
        "friday" => Weekday::Fri,
        "saturday" => Weekday::Sat,
        _ => Weekday::Sun,
    }
}

fn rrule_weekday(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "MO",
        Weekday::Tue => "TU",
        Weekday::Wed => "WE",
        Weekday::Thu => "TH",
        Weekday::Fri => "FR",
        Weekday::Sat => "SA",
        Weekday::Sun => "SU",
    }
}

fn next_occurrence_of_weekday(wd: Weekday, time: NaiveTime) -> DateTime<Utc> {
    let local = Local::now();
    let days_ahead = (wd.num_days_from_monday() as i64
        - local.weekday().num_days_from_monday() as i64)
        .rem_euclid(7);
    let days_ahead = if days_ahead == 0 {
        if local.time() < time {
            0
        } else {
            7
        }
    } else {
        days_ahead
    };
    let target_date = local.date_naive() + Duration::days(days_ahead);
    let naive = target_date.and_time(time);
    local_naive_to_utc(naive)
}

/// The day that is named next to a time, such as "tomorrow at 9", and the words
/// that name it. `t` is needed since a weekday may be today, but only later on.
fn named_day<'a>(p: &Patterns, text: &'a str, t: NaiveTime) -> Option<(NaiveDate, &'a str)> {
    let today = Local::now().date_naive();
    if let Some(m) = p.tomorrow.find(text) {
        return Some((today + Duration::days(1), m.as_str()));
    }
    if let Some(caps) = p.in_days.captures(text) {
        let n: i64 = caps[1].parse().ok()?;
        let each = if caps[2].eq_ignore_ascii_case("week") { 7 } else { 1 };
        return Some((today + Duration::days(n * each), caps.get(0)?.as_str()));
    }
    if let Some((wd, words)) = named_weekday(p, text) {
        let next: DateTime<Local> = next_occurrence_of_weekday(wd, t).into();
        return Some((next.date_naive(), words));
    }
    let m = p.today.find(text).or_else(|| p.tonight.find(text))?;
    // Too late for today, so it can only mean the next one.
    (Local::now().time() < t).then_some((today, m.as_str()))
}

fn named_weekday<'a>(p: &Patterns, text: &'a str) -> Option<(Weekday, &'a str)> {
    let caps = p.weekday.captures_iter(text).find(|c| c.get(1).is_none())?;
    Some((weekday_from_str(&caps[2]), caps.get(0)?.as_str()))
}

pub fn parse_rule_based(text: &str, default_morning: &str) -> ClassificationResult {
    let p = patterns();
    let morning_time =
        parse_hhmm(default_morning).unwrap_or_else(|| NaiveTime::from_hms_opt(8, 0, 0).unwrap());

    let evening_time = NaiveTime::from_hms_opt(18, 0, 0).unwrap();

    let mut extracted_time: Option<DateTime<Utc>> = None;
    let mut rrule: Option<RecurrenceRule> = None;
    let mut cleaned = text.to_string();

    // Recurrence: every day
    if let Some(m) = p.every_day.find(text) {
        let caps = p.every_day.captures(text).unwrap();
        let t = if let (Some(h), mp, ap) = (caps.get(1), caps.get(2), caps.get(3)) {
            parse_time_of_day(h.as_str(), mp.map(|x| x.as_str()), ap.map(|x| x.as_str()))
        } else {
            morning_time
        };
        rrule = Some(RecurrenceRule::new(format!(
            "RRULE:FREQ=DAILY;BYHOUR={};BYMINUTE={};BYSECOND=0",
            t.hour(),
            t.minute()
        )));
        cleaned = cleaned.replacen(m.as_str(), "", 1).trim().to_string();
    }
    // Recurrence: every week
    else if let Some(m) = p.every_week.find(text) {
        let caps = p.every_week.captures(text).unwrap();
        let t = if let (Some(h), mp, ap) = (caps.get(1), caps.get(2), caps.get(3)) {
            parse_time_of_day(h.as_str(), mp.map(|x| x.as_str()), ap.map(|x| x.as_str()))
        } else {
            morning_time
        };
        let now = Local::now();
        let wd = rrule_weekday(now.weekday());
        rrule = Some(RecurrenceRule::new(format!(
            "RRULE:FREQ=WEEKLY;BYDAY={};BYHOUR={};BYMINUTE={};BYSECOND=0",
            wd,
            t.hour(),
            t.minute()
        )));
        cleaned = cleaned.replacen(m.as_str(), "", 1).trim().to_string();
    }
    // Recurrence: every weekday (Mon–Fri)
    else if let Some(caps) = p.every_weekdays.captures(text) {
        let t = if let Some(h) = caps.get(1) {
            parse_time_of_day(
                h.as_str(),
                caps.get(2).map(|x| x.as_str()),
                caps.get(3).map(|x| x.as_str()),
            )
        } else {
            match caps.get(4).map(|x| x.as_str().to_lowercase()).as_deref() {
                Some("afternoon") => NaiveTime::from_hms_opt(14, 0, 0).unwrap(),
                Some("evening") => evening_time,
                _ => morning_time,
            }
        };
        rrule = Some(RecurrenceRule::new(format!(
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR={};BYMINUTE={};BYSECOND=0",
            t.hour(),
            t.minute()
        )));
        let full_match = caps.get(0).unwrap().as_str();
        cleaned = cleaned.replacen(full_match, "", 1).trim().to_string();
    }
    // Recurrence: every <weekday>
    else if let Some(caps) = p.every_weekday.captures(text) {
        let wd_str = caps.get(1).unwrap().as_str();
        let wd = weekday_from_str(wd_str);
        let t = if let (Some(h), mp, ap) = (caps.get(2), caps.get(3), caps.get(4)) {
            parse_time_of_day(h.as_str(), mp.map(|x| x.as_str()), ap.map(|x| x.as_str()))
        } else {
            morning_time
        };
        rrule = Some(RecurrenceRule::new(format!(
            "RRULE:FREQ=WEEKLY;BYDAY={};BYHOUR={};BYMINUTE={};BYSECOND=0",
            rrule_weekday(wd),
            t.hour(),
            t.minute()
        )));
        extracted_time = Some(next_occurrence_of_weekday(wd, t));
        let full_match = caps.get(0).unwrap().as_str();
        cleaned = cleaned.replacen(full_match, "", 1).trim().to_string();
    }

    // One-off: at <time>
    if extracted_time.is_none() {
        if let Some(caps) = p.at_time.captures(text) {
            let mut t = parse_time_of_day(
                caps.get(1).unwrap().as_str(),
                caps.get(2).map(|x| x.as_str()),
                caps.get(3).map(|x| x.as_str()),
            );
            // "Tonight at 8" is not in the morning.
            if caps.get(3).is_none() && (1..12).contains(&t.hour()) && p.later_half.is_match(text) {
                t += Duration::hours(12);
            }
            let from = caps.get(0).unwrap().start();
            let to = (1..=3).rev().find_map(|n| caps.get(n)).unwrap().end();
            cleaned = cleaned.replacen(&text[from..to], "", 1);
            let local = Local::now();
            let day = match named_day(p, text, t) {
                Some((day, words)) => {
                    cleaned = cleaned.replacen(words, "", 1);
                    day
                }
                None if local.time() < t => local.date_naive(),
                None => local.date_naive() + Duration::days(1),
            };
            extracted_time = Some(local_naive_to_utc(day.and_time(t)));
            cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        }
        // One-off: in <n> minutes/hours/days
        else if let Some(caps) = p.in_duration.captures(text) {
            let n: i64 = caps.get(1).unwrap().as_str().parse().unwrap_or(1);
            let unit = caps.get(2).unwrap().as_str().to_lowercase();
            let delta = match unit.as_str() {
                "second" => Duration::seconds(n),
                "minute" => Duration::minutes(n),
                "hour" => Duration::hours(n),
                "day" => Duration::days(n),
                "week" => Duration::weeks(n),
                _ => Duration::minutes(n),
            };
            extracted_time = Some(Utc::now() + delta);
            let full_match = caps.get(0).unwrap().as_str();
            cleaned = cleaned.replacen(full_match, "", 1).trim().to_string();
        }
        // One-off: word-form durations, "in an hour", "in a couple of hours", "in half an hour"
        else if let Some(m) = p.in_duration_word.find(text) {
            let phrase = m.as_str().to_lowercase();
            let delta = if phrase.contains("half") {
                Duration::minutes(30)
            } else if phrase.contains("couple") {
                if phrase.contains("hour") {
                    Duration::hours(2)
                } else {
                    Duration::minutes(2)
                }
            } else if phrase.contains("few") {
                Duration::hours(3)
            } else if phrase.contains("hour") {
                Duration::hours(1)
            } else {
                Duration::minutes(1)
            };
            extracted_time = Some(Utc::now() + delta);
            cleaned = cleaned.replacen(m.as_str(), "", 1).trim().to_string();
        }
        // One-off: tomorrow [morning/evening]
        else if let Some(m) = p.tomorrow.find(text) {
            let lower = m.as_str().to_lowercase();
            let t = if lower.contains("evening") || lower.contains("afternoon") {
                evening_time
            } else {
                morning_time
            };
            let local = Local::now();
            let target = (local.date_naive() + Duration::days(1)).and_time(t);
            extracted_time = Some(local_naive_to_utc(target));
            cleaned = cleaned.replacen(m.as_str(), "", 1).trim().to_string();
        }
        // One-off: [on|next] <weekday>
        else if let Some((wd, words)) = named_weekday(p, text) {
            extracted_time = Some(next_occurrence_of_weekday(wd, morning_time));
            cleaned = cleaned.replacen(words, "", 1).trim().to_string();
        }
        // One-off: "tonight" / "this evening"; anchors to 21:00
        else if let Some(m) = p.tonight.find(text) {
            let local = Local::now();
            let anchor = NaiveTime::from_hms_opt(21, 0, 0).unwrap();
            let target = if local.time() < anchor {
                local.date_naive().and_time(anchor)
            } else {
                (local.date_naive() + Duration::days(1)).and_time(anchor)
            };
            extracted_time = Some(local_naive_to_utc(target));
            cleaned = cleaned.replacen(m.as_str(), "", 1).trim().to_string();
        }
    }

    // Strip stray time-of-day words once any time or recurrence signal was found
    if extracted_time.is_some() || rrule.is_some() {
        cleaned = p
            .morning_evening
            .replace_all(&cleaned, "")
            .trim()
            .to_string();
    }

    // Infer note type
    let note_type = infer_type(text, extracted_time.is_some(), rrule.is_some());

    // Trim artifacts
    cleaned = cleaned
        .trim_matches(|c: char| c.is_whitespace() || c == ',')
        .to_string();
    if cleaned.is_empty() {
        cleaned = text.to_string();
    }

    // Calibrated confidence: high when structural signals drove the decision,
    // low when we fell back to "note" with no positive evidence.
    let confidence = if rrule.is_some() || extracted_time.is_some() {
        0.95 // time/recurrence extraction is deterministic
    } else {
        match &note_type {
            NoteType::Todo | NoteType::Question => 0.88, // strong lexical anchors
            NoteType::Idea => 0.84,
            NoteType::Reminder => 0.95, // shouldn't reach here without time
            NoteType::Note => 0.45,     // no signal: Tier 2 should weigh in
            _ => 0.60,
        }
    };

    ClassificationResult {
        note_type,
        time: extracted_time,
        rrule,
        body: cleaned,
        confidence,
    }
}

/// Resolve the editor's free-text Time field. Unlike body classification, this
/// accepts the absolute local stamps the editor itself displays.
pub fn parse_time_input(text: &str, default_morning: &str) -> Option<DateTime<Utc>> {
    let morning_time =
        parse_hhmm(default_morning).unwrap_or_else(|| NaiveTime::from_hms_opt(8, 0, 0).unwrap());
    if let Some(caps) = patterns().absolute_datetime.captures(text) {
        if let Some(t) = parse_absolute_datetime(&caps, morning_time) {
            return Some(t);
        }
    }
    parse_rule_based(text, default_morning).time
}

fn infer_type(text: &str, has_time: bool, has_rrule: bool) -> NoteType {
    let lower = text.to_lowercase();
    if has_rrule || has_time {
        return NoteType::Reminder;
    }
    // Explicit idea labels win over incidental action words ("idea: buy a
    // bookshelf" is an idea, not a todo). "ideal ..." is deliberately excluded.
    if lower.starts_with("idea:")
        || lower.starts_with("idea ")
        || lower.starts_with("ideas:")
        || lower.starts_with("ideas for ")
    {
        return NoteType::Idea;
    }
    if lower.contains("buy ")
        || lower.contains("pick up")
        || lower.contains("clean ")
        || lower.starts_with("call ")
        || lower.starts_with("email ")
        || lower.starts_with("fix ")
        || lower.starts_with("check ")
        || lower.starts_with("finish ")
        || lower.starts_with("write ")
        || lower.starts_with("update ")
        || lower.starts_with("prepare ")
        || lower.starts_with("schedule ")
        || lower.starts_with("organize ")
        || lower.starts_with("deploy ")
        || lower.starts_with("install ")
        || lower.starts_with("send ")
        || lower.starts_with("submit ")
        || lower.starts_with("create ")
        || lower.starts_with("setup ")
        || lower.starts_with("restore ")
        || lower.starts_with("archive ")
        || lower.starts_with("export ")
        || lower.starts_with("import ")
        || lower.starts_with("approve ")
        || lower.starts_with("configure ")
        || lower.starts_with("refactor ")
        || lower.starts_with("review ")
    {
        return NoteType::Todo;
    }
    if lower.starts_with("what if ")
        || lower.contains("could ")
        || lower.contains("maybe ")
        || lower.starts_with("should we ")
    {
        return NoteType::Idea;
    }
    if lower.starts_with("why ")
        || lower.starts_with("how ")
        || (lower.starts_with("what ") && !lower.starts_with("what if "))
        || lower.starts_with("when ")
        || lower.starts_with("where ")
        || lower.starts_with("who ")
        || lower.starts_with("will ")
        || lower.starts_with("is ")
        || lower.starts_with("are ")
        || lower.starts_with("did ")
        || lower.starts_with("does ")
        || lower.ends_with('?')
    {
        return NoteType::Question;
    }
    NoteType::Note
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (String, NoteType, Option<DateTime<Local>>) {
        let read = parse_rule_based(text, "08:00");
        (read.body, read.note_type, read.time.map(Into::into))
    }

    #[test]
    fn a_named_day_goes_with_the_time() {
        let today = Local::now().date_naive();
        let clock = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        // Early and late, so that one of them is always still to come today.
        for (text, body, days, t) in [
            ("dentist tomorrow at 23:59", "dentist", 1, clock(23, 59)),
            ("dentist tomorrow at 0:01", "dentist", 1, clock(0, 1)),
            ("call mum at 9am tomorrow", "call mum", 1, clock(9, 0)),
            ("tomorrow evening at 7 eat", "eat", 1, clock(19, 0)),
            ("pay rent in 3 days at 10", "pay rent", 3, clock(10, 0)),
        ] {
            let (said, kind, time) = read(text);
            let time = time.expect(text);
            assert_eq!((said.as_str(), kind), (body, NoteType::Reminder), "{text}");
            assert_eq!(time.date_naive(), today + Duration::days(days), "{text}");
            assert_eq!(time.time(), t, "{text}");
        }
        assert_eq!(read("film tonight at 8").2.unwrap().time(), clock(20, 0));
    }

    #[test]
    fn weekdays_need_no_next() {
        for (text, body, wd) in [
            ("bins on monday", "bins", Weekday::Mon),
            ("film saturday at 20:15", "film", Weekday::Sat),
            ("next friday at 9 call bob", "call bob", Weekday::Fri),
        ] {
            let (said, kind, time) = read(text);
            assert_eq!((said.as_str(), kind), (body, NoteType::Reminder), "{text}");
            let time = time.expect(text);
            assert_eq!(time.weekday(), wd, "{text}");
            assert!(time > Local::now(), "{text}");
        }
    }

    #[test]
    fn what_is_no_time_stays_text() {
        for text in ["at 25:00", "at 9:75", "look at 1000 things", "at 5th avenue", "the photos from last monday", "ask about the table for saturday", "sun hat"] {
            assert_eq!(read(text).2, None, "{text}");
            assert_eq!(read(text).0, text);
        }
    }

    use chrono::{Datelike, Local, Timelike, Utc};

    fn p(text: &str) -> ClassificationResult {
        parse_rule_based(text, "08:00")
    }

    fn p_morning(text: &str, morning: &str) -> ClassificationResult {
        parse_rule_based(text, morning)
    }

    // ---- NoteType inference ----

    #[test]
    fn todo_buy() {
        assert_eq!(p("buy groceries").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_pick_up() {
        assert_eq!(p("pick up dry cleaning").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_fix() {
        assert_eq!(p("fix the broken test").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_check() {
        assert_eq!(p("check the deploy status").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_call() {
        assert_eq!(p("call the dentist").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_finish() {
        assert_eq!(p("finish the PR description").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_write() {
        assert_eq!(p("write release notes").note_type, NoteType::Todo);
    }

    #[test]
    fn todo_update() {
        assert_eq!(p("update breadman dependencies").note_type, NoteType::Todo);
    }

    #[test]
    fn question_why() {
        assert_eq!(
            p("why does nmcli drop on suspend").note_type,
            NoteType::Question
        );
    }

    #[test]
    fn question_how() {
        assert_eq!(
            p("how do I configure zbus async").note_type,
            NoteType::Question
        );
    }

    #[test]
    fn question_what_prefix() {
        assert_eq!(
            p("what is the difference between Arc and Rc").note_type,
            NoteType::Question
        );
    }

    #[test]
    fn question_ends_with_mark() {
        assert_eq!(p("is this thread safe?").note_type, NoteType::Question);
        assert_eq!(p("does GTK4 run on Wayland?").note_type, NoteType::Question);
    }

    #[test]
    fn idea_what_if() {
        assert_eq!(
            p("what if breadman had a calendar view").note_type,
            NoteType::Idea
        );
    }

    #[test]
    fn idea_prefix() {
        assert_eq!(
            p("idea: reactive state module in Lua").note_type,
            NoteType::Idea
        );
    }

    #[test]
    fn idea_maybe() {
        assert_eq!(
            p("maybe we could cache the ONNX model").note_type,
            NoteType::Idea
        );
    }

    #[test]
    fn idea_could() {
        assert_eq!(
            p("the sidebar could show counts per type").note_type,
            NoteType::Idea
        );
    }

    #[test]
    fn idea_plural_prefix_bookshelf() {
        let r = p("Ideas for the weekend: build a bookshelf");
        assert_eq!(r.note_type, NoteType::Idea);
        assert_eq!(r.confidence, 0.84);
    }

    #[test]
    fn idea_prefix_wins_over_incidental_action_word() {
        assert_eq!(p("idea: buy a bookshelf").note_type, NoteType::Idea);
    }

    #[test]
    fn ideal_is_not_an_idea() {
        assert_eq!(p("ideal temperature is 20C").note_type, NoteType::Note);
    }

    #[test]
    fn note_generic_observation() {
        assert_eq!(p("meeting went well").note_type, NoteType::Note);
        assert_eq!(p("the new keyboard feels great").note_type, NoteType::Note);
    }

    // ---- Time extraction: at <time> ----

    #[test]
    fn at_time_pm_is_reminder_type() {
        assert_eq!(p("pack bag at 7pm").note_type, NoteType::Reminder);
    }

    #[test]
    fn at_time_am_is_reminder_type() {
        assert_eq!(p("standup at 9am").note_type, NoteType::Reminder);
    }

    #[test]
    fn at_time_pm_correct_hour() {
        let r = p("dinner reservation at 7pm");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 19);
    }

    #[test]
    fn at_time_am_correct_hour() {
        let r = p("meeting at 10am");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 10);
    }

    #[test]
    fn at_time_noon() {
        let r = p("lunch at 12pm");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 12);
    }

    #[test]
    fn at_time_with_minutes() {
        let r = p("call mum at 6:30pm");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 18);
        assert_eq!(local.minute(), 30);
    }

    #[test]
    fn at_time_no_ampm_bare_number() {
        // "at 14" should parse as 14:00
        let r = p("check logs at 14");
        assert!(r.time.is_some());
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 14);
    }

    #[test]
    fn at_time_is_in_the_future() {
        let r = p("check servers at 11pm");
        assert!(r.time.unwrap() > Utc::now());
    }

    // ---- Time input: absolute local stamps ----

    #[test]
    fn absolute_stamp_round_trips_editor_format() {
        let t = parse_time_input("2026-08-01 09:00", "08:00").expect("stamp should parse");
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(
            local.date_naive(),
            NaiveDate::from_ymd_opt(2026, 8, 1).unwrap()
        );
        assert_eq!(local.hour(), 9);
        assert_eq!(local.minute(), 0);
    }

    #[test]
    fn absolute_stamp_with_t_separator() {
        let local: chrono::DateTime<Local> = parse_time_input("2030-01-15T10:30", "08:00")
            .expect("stamp should parse")
            .into();
        assert_eq!(
            local.date_naive(),
            NaiveDate::from_ymd_opt(2030, 1, 15).unwrap()
        );
        assert_eq!(local.hour(), 10);
        assert_eq!(local.minute(), 30);
    }

    #[test]
    fn absolute_stamp_without_time_uses_morning_default() {
        let local: chrono::DateTime<Local> = parse_time_input("2030-01-15", "08:00")
            .expect("date should parse")
            .into();
        assert_eq!(
            local.date_naive(),
            NaiveDate::from_ymd_opt(2030, 1, 15).unwrap()
        );
        assert_eq!(local.hour(), 8);
    }

    #[test]
    fn invalid_absolute_stamp_is_ignored() {
        assert!(parse_time_input("2026-13-45 09:00", "08:00").is_none());
    }

    #[test]
    fn body_classification_does_not_treat_a_date_as_a_reminder() {
        // Absolute stamps belong to the Time field, not to free-text notes.
        let r = p("release notes for 2026-08-01 09:00 shipped");
        assert_eq!(r.note_type, NoteType::Note);
        assert!(r.time.is_none());
    }

    // ---- Repeat presets ----

    #[test]
    fn preset_none_is_empty() {
        assert_eq!(preset_rrule("none", "", "08:00").as_deref(), Some(""));
    }

    #[test]
    fn preset_daily_uses_time_from_time_text() {
        let rule = preset_rrule("daily", "2030-01-15 10:30", "08:00").unwrap();
        assert_eq!(rule, "RRULE:FREQ=DAILY;BYHOUR=10;BYMINUTE=30;BYSECOND=0");
    }

    #[test]
    fn preset_daily_falls_back_to_default_morning() {
        let rule = preset_rrule("daily", "", "07:15").unwrap();
        assert_eq!(rule, "RRULE:FREQ=DAILY;BYHOUR=7;BYMINUTE=15;BYSECOND=0");
    }

    #[test]
    fn preset_weekly_uses_anchor_weekday() {
        // 2030-01-15 is a Tuesday.
        let rule = preset_rrule("weekly", "2030-01-15 10:30", "08:00").unwrap();
        assert_eq!(
            rule,
            "RRULE:FREQ=WEEKLY;BYDAY=TU;BYHOUR=10;BYMINUTE=30;BYSECOND=0"
        );
    }

    #[test]
    fn preset_monthly_uses_anchor_day() {
        let rule = preset_rrule("monthly", "2030-01-15 10:30", "08:00").unwrap();
        assert_eq!(
            rule,
            "RRULE:FREQ=MONTHLY;BYMONTHDAY=15;BYHOUR=10;BYMINUTE=30;BYSECOND=0"
        );
    }

    #[test]
    fn preset_weekdays_is_monday_to_friday() {
        let rule = preset_rrule("weekdays", "2030-01-15 10:30", "08:00").unwrap();
        assert_eq!(
            rule,
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=10;BYMINUTE=30;BYSECOND=0"
        );
    }

    #[test]
    fn preset_unknown_key_is_rejected() {
        assert!(preset_rrule("fortnightly", "", "08:00").is_none());
    }

    // ---- Time extraction: in <duration> ----

    #[test]
    fn in_30_minutes_correct_delta() {
        let before = Utc::now();
        let r = p("take a break in 30 minutes");
        let t = r.time.unwrap();
        let delta = (t - before).num_seconds();
        assert!((29 * 60..=31 * 60).contains(&delta), "delta was {}s", delta);
    }

    #[test]
    fn in_1_minute() {
        let before = Utc::now();
        let r = p("ping in 1 minute");
        let delta = (r.time.unwrap() - before).num_seconds();
        assert!((55..=65).contains(&delta), "delta was {}s", delta);
    }

    #[test]
    fn in_2_hours_correct_delta() {
        let before = Utc::now();
        let r = p("review PR in 2 hours");
        let delta_min = (r.time.unwrap() - before).num_minutes();
        assert!(
            (119..=121).contains(&delta_min),
            "delta was {}min",
            delta_min
        );
    }

    #[test]
    fn in_3_days_correct_delta() {
        let before = Utc::now();
        let r = p("follow up in 3 days");
        let delta_h = (r.time.unwrap() - before).num_hours();
        assert!((71..=73).contains(&delta_h), "delta was {}h", delta_h);
    }

    // ---- Time extraction: tomorrow ----

    #[test]
    fn tomorrow_morning_correct_date_and_hour() {
        let r = p("sync tomorrow morning");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        let expected = (Local::now() + Duration::days(1)).date_naive();
        assert_eq!(local.date_naive(), expected);
        assert_eq!(local.hour(), 8);
        assert_eq!(local.minute(), 0);
    }

    #[test]
    fn tomorrow_morning_respects_custom_morning_time() {
        let r = p_morning("standup tomorrow morning", "09:30");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 9);
        assert_eq!(local.minute(), 30);
    }

    #[test]
    fn tomorrow_evening_hour() {
        let r = p("call family tomorrow evening");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        let expected = (Local::now() + Duration::days(1)).date_naive();
        assert_eq!(local.date_naive(), expected);
        assert_eq!(local.hour(), 18);
    }

    #[test]
    fn tomorrow_alone_uses_morning_time() {
        let r = p("dentist appointment tomorrow");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 8);
    }

    #[test]
    fn tomorrow_type_is_reminder() {
        assert_eq!(p("gym tomorrow morning").note_type, NoteType::Reminder);
    }

    // ---- Time extraction: next <weekday> ----

    #[test]
    fn next_monday_is_monday() {
        let r = p("dentist next monday");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.weekday(), chrono::Weekday::Mon);
        assert!(r.time.unwrap() > Utc::now());
    }

    #[test]
    fn next_friday_is_friday() {
        let r = p("team lunch next friday");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.weekday(), chrono::Weekday::Fri);
    }

    #[test]
    fn next_weekday_at_morning_hour() {
        let r = p("meeting next wednesday");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 8);
    }

    // ---- Recurrence rules ----

    #[test]
    fn every_day_daily_rrule() {
        let r = p("take medication every day");
        let rule = r.rrule.expect("rrule should be set");
        assert!(
            rule.as_str().contains("FREQ=DAILY"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_day_type_is_reminder() {
        assert_eq!(p("take vitamin every day").note_type, NoteType::Reminder);
    }

    #[test]
    fn every_day_at_time_byhour() {
        let r = p("stand every day at 7am");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("BYHOUR=7"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYMINUTE=0"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_monday_weekly_with_byday() {
        let r = p("standup every monday");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("FREQ=WEEKLY"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYDAY=MO"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_friday_at_time_rrule() {
        let r = p("team lunch every friday at 1pm");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("BYDAY=FR"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYHOUR=13"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_sunday_evening_rrule() {
        let r = p("family call every sunday at 7pm");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("BYDAY=SU"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYHOUR=19"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_wednesday_sets_first_time() {
        let r = p("review PRs every wednesday at 10am");
        assert!(r.time.is_some(), "recurrence should set initial time");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.weekday(), chrono::Weekday::Wed);
    }

    #[test]
    fn every_week_at_time_rrule() {
        let r = p("retro every week at 4pm");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("FREQ=WEEKLY"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYHOUR=16"),
            "rule: {}",
            rule.as_str()
        );
    }

    // ---- Body cleaning ----

    #[test]
    fn at_time_removed_from_body() {
        let r = p("pack calculator in bag at 7pm");
        assert!(
            !r.body.to_lowercase().contains("at 7pm"),
            "body: {:?}",
            r.body
        );
        assert!(r.body.contains("pack calculator"), "body: {:?}", r.body);
    }

    #[test]
    fn in_duration_removed_from_body() {
        let r = p("call dentist in 30 minutes");
        assert!(!r.body.contains("in 30 minutes"), "body: {:?}", r.body);
        assert!(r.body.contains("call dentist"), "body: {:?}", r.body);
    }

    #[test]
    fn every_day_removed_from_body() {
        let r = p("take vitamin every day at 8am");
        assert!(
            !r.body.to_lowercase().contains("every day"),
            "body: {:?}",
            r.body
        );
        assert!(r.body.contains("take vitamin"), "body: {:?}", r.body);
    }

    #[test]
    fn body_never_empty_after_stripping() {
        for text in &[
            "tomorrow morning",
            "every day at 8am",
            "at 9pm",
            "in 5 minutes",
        ] {
            let r = p(text);
            assert!(!r.body.is_empty(), "body was empty for '{}'", text);
        }
    }

    #[test]
    fn plain_text_body_unchanged() {
        let r = p("meeting went well, follow up needed");
        assert_eq!(r.body, "meeting went well, follow up needed");
    }

    // ---- Edge cases ----

    #[test]
    fn empty_string_does_not_panic() {
        let r = p("");
        assert!(!r.body.is_empty() || r.body.is_empty()); // just don't panic
    }

    #[test]
    fn whitespace_only_does_not_panic() {
        let _ = p("   ");
    }

    #[test]
    fn confidence_is_in_range() {
        for text in &["buy milk", "why?", "idea: tabs", "meeting done"] {
            let r = p(text);
            assert!(
                r.confidence >= 0.0 && r.confidence <= 1.0,
                "confidence {} for '{}'",
                r.confidence,
                text
            );
        }
    }

    #[test]
    fn buy_with_at_store_not_parsed_as_time() {
        // "at the store" should NOT parse as a time expression since there is no digit after "at"
        let r = p("buy milk at the store");
        // Should still be a Todo (no time extracted)
        assert_eq!(r.note_type, NoteType::Todo);
    }

    // ---- Word-form durations (in_duration_word) ----

    #[test]
    fn in_an_hour_sets_time() {
        let before = Utc::now();
        let r = p("check on the server in an hour");
        let delta_min = (r.time.unwrap() - before).num_minutes();
        assert!((59..=61).contains(&delta_min), "delta was {}min", delta_min);
    }

    #[test]
    fn in_an_hour_type_is_reminder() {
        assert_eq!(
            p("check on the deployment in an hour").note_type,
            NoteType::Reminder
        );
    }

    #[test]
    fn in_an_hour_stripped_from_body() {
        let r = p("check on the deployment in an hour");
        assert!(
            !r.body.to_lowercase().contains("in an hour"),
            "body: {:?}",
            r.body
        );
        assert!(
            r.body.contains("check on the deployment"),
            "body: {:?}",
            r.body
        );
    }

    #[test]
    fn in_a_couple_of_hours_sets_two_hours() {
        let before = Utc::now();
        let r = p("in a couple of hours remind me to check the oven");
        let delta_min = (r.time.unwrap() - before).num_minutes();
        assert!(
            (119..=121).contains(&delta_min),
            "delta was {}min",
            delta_min
        );
    }

    #[test]
    fn in_a_couple_of_hours_is_reminder() {
        assert_eq!(
            p("in a couple of hours remind me to check the oven").note_type,
            NoteType::Reminder
        );
    }

    #[test]
    fn in_a_few_hours_sets_three_hours() {
        let before = Utc::now();
        let r = p("in a few hours we need to submit this");
        let delta_h = (r.time.unwrap() - before).num_hours();
        assert_eq!(delta_h, 3, "expected 3h, got {}", delta_h);
    }

    #[test]
    fn in_half_an_hour_sets_thirty_minutes() {
        let before = Utc::now();
        let r = p("in half an hour submit the report");
        let delta_min = (r.time.unwrap() - before).num_minutes();
        assert!((29..=31).contains(&delta_min), "delta was {}min", delta_min);
    }

    // ---- Tonight / this evening ----

    #[test]
    fn tonight_type_is_reminder() {
        assert_eq!(
            p("tonight watch the football").note_type,
            NoteType::Reminder
        );
    }

    #[test]
    fn tonight_anchors_to_21h() {
        let r = p("tonight put the bins out");
        let local: chrono::DateTime<Local> = r.time.unwrap().into();
        assert_eq!(local.hour(), 21);
    }

    #[test]
    fn tonight_stripped_from_body() {
        let r = p("tonight put the bins out");
        assert!(
            !r.body.to_lowercase().contains("tonight"),
            "body: {:?}",
            r.body
        );
        assert!(r.body.contains("put the bins out"), "body: {:?}", r.body);
    }

    #[test]
    fn this_evening_type_is_reminder() {
        assert_eq!(
            p("this evening water the plants").note_type,
            NoteType::Reminder
        );
    }

    #[test]
    fn this_evening_stripped_from_body() {
        let r = p("this evening water the plants");
        assert!(
            !r.body.to_lowercase().contains("this evening"),
            "body: {:?}",
            r.body
        );
        assert!(r.body.contains("water the plants"), "body: {:?}", r.body);
    }

    // ---- Every weekday (Mon–Fri) ----

    #[test]
    fn every_weekday_is_not_matched_by_every_week() {
        let r = p("every weekday morning check email");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("BYDAY=MO,TU,WE,TH,FR"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_weekday_type_is_reminder() {
        assert_eq!(
            p("every weekday morning check email").note_type,
            NoteType::Reminder
        );
    }

    #[test]
    fn every_weekday_morning_uses_morning_time() {
        let r = p("every weekday morning standup");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("BYHOUR=8"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_weekday_at_time_uses_explicit_hour() {
        let r = p("every weekday at 9am standup");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("BYDAY=MO,TU,WE,TH,FR"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYHOUR=9"),
            "rule: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_weekday_body_cleaned() {
        let r = p("every weekday morning check email");
        assert!(
            !r.body.to_lowercase().contains("every weekday"),
            "body: {:?}",
            r.body
        );
        assert!(
            !r.body.to_lowercase().contains("morning"),
            "body: {:?}",
            r.body
        );
        assert!(r.body.contains("check email"), "body: {:?}", r.body);
    }

    #[test]
    fn every_week_not_confused_by_weekday() {
        // "every weekday" should NOT produce a BYDAY equal to the current weekday
        let r = p("every weekday morning check email");
        let rule = r.rrule.unwrap();
        assert!(
            !rule.as_str().contains("BYDAY=MO;"),
            "every_week matched weekday: {}",
            rule.as_str()
        );
    }

    #[test]
    fn every_week_still_works_after_fix() {
        let r = p("retro every week at 4pm");
        let rule = r.rrule.unwrap();
        assert!(
            rule.as_str().contains("FREQ=WEEKLY"),
            "rule: {}",
            rule.as_str()
        );
        assert!(
            rule.as_str().contains("BYHOUR=16"),
            "rule: {}",
            rule.as_str()
        );
    }
}
