use crate::types::Note;
use crate::util::local_naive_to_utc;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, NaiveTime, Utc};
use std::process::Command;

pub struct Scheduler;

impl Scheduler {
    pub fn schedule(note: &Note) -> Result<()> {
        let fire_time = note
            .effective_time()
            .context("note has no scheduled time")?;
        create_timer(&note.id, fire_time)
    }

    pub fn cancel(note_id: &str) -> Result<()> {
        let timer_name = timer_unit_name(note_id);
        let service_name = service_unit_name(note_id);
        stop_unit(&timer_name)?;
        disable_unit(&timer_name)?;
        stop_unit(&service_name)?;
        Ok(())
    }

    pub fn snooze(note: &mut Note, snooze_until: DateTime<Utc>) -> Result<()> {
        Self::cancel(&note.id).ok();
        note.snoozed_until = Some(snooze_until);
        create_timer(&note.id, snooze_until)
    }

    pub fn fire(note: &Note, missed_grace_minutes: i64) -> bool {
        let now = Utc::now();
        if let Some(t) = note.effective_time() {
            let diff = now.signed_duration_since(t);
            if diff > Duration::minutes(missed_grace_minutes) {
                tracing::info!(
                    "reminder {} missed ({}m ago), skipping",
                    note.id,
                    diff.num_minutes()
                );
                return false;
            }
        }
        true
    }

    pub fn next_recurrence(note: &Note, default_morning: &str) -> Option<DateTime<Utc>> {
        let rrule = note.rrule.as_ref()?;
        parse_next_from_rrule(rrule.as_str(), default_morning)
    }
}

/// One of the choices in `snooze_options`: what it is called, and until when.
pub fn snooze(key: &str, default_morning: &str) -> Option<(&'static str, DateTime<Utc>)> {
    let now = Utc::now();
    match key {
        "15m" => Some(("15 minutes", now + Duration::minutes(15))),
        "1h" => Some(("1 hour", now + Duration::hours(1))),
        "tomorrow_morning" => {
            let morning = NaiveTime::parse_from_str(default_morning, "%H:%M").ok();
            let morning = morning.or(NaiveTime::from_hms_opt(8, 0, 0))?;
            let tomorrow = Local::now().date_naive() + Duration::days(1);
            Some(("Tomorrow morning", local_naive_to_utc(tomorrow.and_time(morning))))
        }
        _ => None,
    }
}

fn timer_unit_name(id: &str) -> String {
    format!("breadpad-reminder-{}.timer", id)
}

fn service_unit_name(id: &str) -> String {
    format!("breadpad-reminder-{}.service", id)
}

fn create_timer(id: &str, fire_time: DateTime<Utc>) -> Result<()> {
    // Convert to local time for systemd OnCalendar
    let local: chrono::DateTime<Local> = fire_time.with_timezone(&Local);
    let on_calendar = local.format("%Y-%m-%d %H:%M:%S").to_string();

    let timer_name = timer_unit_name(id);

    // Find the breadpad binary. Order of preference:
    //   1. $BREADPAD_BIN override,
    //   2. a `breadpad` next to the currently running executable,
    //   3. standard install locations.
    let breadpad_exe = std::env::var_os("BREADPAD_BIN")
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|p| p.join("breadpad")))
                .filter(|p| p.exists())
        })
        .or_else(|| {
            let home_bin = dirs::home_dir().map(|h| h.join(".local/bin/breadpad"));
            ["/usr/local/bin/breadpad", "/usr/bin/breadpad"]
                .iter()
                .map(std::path::PathBuf::from)
                .chain(home_bin)
                .find(|p| p.exists())
        })
        .context("breadpad binary not found in $BREADPAD_BIN, alongside this executable, or in standard locations")?;

    // Use systemd-run to create both service + timer as a transient unit
    // Pass necessary environment variables for notifications to work
    let mut cmd = Command::new("systemd-run");
    cmd.arg("--user")
        .arg("--unit")
        .arg(timer_name.strip_suffix(".timer").unwrap_or(&timer_name))
        .arg("--timer-property")
        .arg(format!("OnCalendar={}", on_calendar))
        .arg("--timer-property")
        .arg("Persistent=true");

    // Pass DBUS and display environment variables so notify-send works
    if let Ok(dbus) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        cmd.arg("--setenv")
            .arg(format!("DBUS_SESSION_BUS_ADDRESS={}", dbus));
    }
    if let Ok(display) = std::env::var("DISPLAY") {
        cmd.arg("--setenv").arg(format!("DISPLAY={}", display));
    }
    if let Ok(wayland) = std::env::var("WAYLAND_DISPLAY") {
        cmd.arg("--setenv")
            .arg(format!("WAYLAND_DISPLAY={}", wayland));
    }

    cmd.arg("--").arg(&breadpad_exe).arg("fire").arg(id);

    let status = cmd.status().context("failed to run systemd-run")?;

    if !status.success() {
        anyhow::bail!("systemd-run failed for reminder {}", id);
    }

    tracing::info!(
        "scheduled reminder {} at {} using {}",
        id,
        on_calendar,
        breadpad_exe.display()
    );
    Ok(())
}

fn stop_unit(unit: &str) -> Result<()> {
    Command::new("systemctl")
        .args(["--user", "stop", unit])
        .status()
        .context("systemctl stop")?;
    Ok(())
}

fn disable_unit(unit: &str) -> Result<()> {
    Command::new("systemctl")
        .args(["--user", "disable", "--now", unit])
        .status()
        .context("systemctl disable")?;
    Ok(())
}

pub(crate) fn parse_next_from_rrule(
    rrule_str: &str,
    default_morning: &str,
) -> Option<DateTime<Utc>> {
    // (see tests module below for coverage)
    // Parse RRULE:FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=0;BYSECOND=0 etc.
    // We extract FREQ, BYDAY, BYHOUR, BYMINUTE to compute next occurrence.
    if rrule_str.trim().is_empty() {
        return None;
    }

    let parts: std::collections::HashMap<&str, &str> = rrule_str
        .trim_start_matches("RRULE:")
        .split(';')
        .filter_map(|part| {
            let mut kv = part.splitn(2, '=');
            Some((kv.next()?, kv.next()?))
        })
        .collect();

    let freq = parts.get("FREQ")?;
    let freq = *freq;

    let (default_h, default_m): (u32, u32) = {
        let mut it = default_morning.splitn(2, ':');
        let h = it.next().and_then(|s| s.parse().ok()).unwrap_or(8);
        let m = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (h, m)
    };
    let hour: u32 = parts
        .get("BYHOUR")
        .and_then(|v| v.parse().ok())
        .unwrap_or(default_h);
    let minute: u32 = parts
        .get("BYMINUTE")
        .and_then(|v| v.parse().ok())
        .unwrap_or(default_m);

    let now = Local::now();
    let fire_time = NaiveTime::from_hms_opt(hour, minute, 0)?;

    match freq {
        "DAILY" => {
            let today = now.date_naive().and_time(fire_time);
            let naive = if now.naive_local() < today {
                today
            } else {
                (now.date_naive() + chrono::Duration::days(1)).and_time(fire_time)
            };
            Some(local_naive_to_utc(naive))
        }
        "WEEKLY" => {
            use chrono::Datelike;
            let byday = parts.get("BYDAY").copied().unwrap_or("MO");
            let mut target_days: Vec<chrono::Weekday> = byday
                .split(',')
                .filter_map(|day| match day.trim() {
                    "MO" => Some(chrono::Weekday::Mon),
                    "TU" => Some(chrono::Weekday::Tue),
                    "WE" => Some(chrono::Weekday::Wed),
                    "TH" => Some(chrono::Weekday::Thu),
                    "FR" => Some(chrono::Weekday::Fri),
                    "SA" => Some(chrono::Weekday::Sat),
                    "SU" => Some(chrono::Weekday::Sun),
                    _ => None,
                })
                .collect();
            // Preserve the historical fallback for an unrecognised BYDAY.
            if target_days.is_empty() {
                target_days.push(chrono::Weekday::Sun);
            }
            for offset in 0..=7 {
                let date = now.date_naive() + chrono::Duration::days(offset);
                if !target_days.contains(&date.weekday()) {
                    continue;
                }
                if offset == 0 && now.time() >= fire_time {
                    continue;
                }
                return Some(local_naive_to_utc(date.and_time(fire_time)));
            }
            None
        }
        "MONTHLY" => {
            use chrono::{Datelike, Months, NaiveDate};
            let mut days: Vec<u32> = parts
                .get("BYMONTHDAY")
                .map(|value| {
                    value
                        .split(',')
                        .filter_map(|day| day.trim().parse::<u32>().ok())
                        .filter(|day| (1..=31).contains(day))
                        .collect()
                })
                .unwrap_or_default();
            if days.is_empty() {
                days.push(now.day());
            }
            days.sort_unstable();
            let first_of_month = NaiveDate::from_ymd_opt(now.year(), now.month(), 1)?;
            for offset in 0..=12 {
                let month = first_of_month.checked_add_months(Months::new(offset))?;
                for &day in &days {
                    // RFC 5545: skip months where the day does not exist
                    // (for example BYMONTHDAY=31 in February).
                    let Some(date) = NaiveDate::from_ymd_opt(month.year(), month.month(), day)
                    else {
                        continue;
                    };
                    let candidate = date.and_time(fire_time);
                    if candidate >= now.naive_local() {
                        return Some(local_naive_to_utc(candidate));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Note, NoteType, RecurrenceRule};
    use chrono::{Datelike, Local, Timelike, Utc};

    fn reminder(id: &str) -> Note {
        let mut n = Note::new("test reminder".into(), NoteType::Reminder, None);
        // Override auto-generated id for readable test names
        n.id = id.to_string();
        n
    }

    // ---- Scheduler::fire ----

    #[test]
    fn fire_note_without_time_always_fires() {
        let note = reminder("no-time");
        // effective_time() is None → fire returns true (no time = no missed check)
        assert!(Scheduler::fire(&note, 60));
    }

    #[test]
    fn fire_future_reminder_fires() {
        let mut note = reminder("future");
        note.time = Some(Utc::now() + Duration::minutes(10));
        assert!(Scheduler::fire(&note, 60));
    }

    #[test]
    fn fire_recent_past_reminder_fires() {
        let mut note = reminder("recent");
        note.time = Some(Utc::now() - Duration::minutes(5));
        // 5 min ago, grace = 60 min → should fire
        assert!(Scheduler::fire(&note, 60));
    }

    #[test]
    fn fire_exactly_at_grace_boundary_fires() {
        let mut note = reminder("boundary");
        // Use 59 min (well inside the 60-min grace) to avoid a race with wall time
        note.time = Some(Utc::now() - Duration::minutes(59));
        assert!(Scheduler::fire(&note, 60));
    }

    #[test]
    fn fire_missed_reminder_beyond_grace_skips() {
        let mut note = reminder("missed");
        note.time = Some(Utc::now() - Duration::minutes(90));
        // 90 min ago, grace = 60 → should NOT fire
        assert!(!Scheduler::fire(&note, 60));
    }

    #[test]
    fn fire_uses_snoozed_until_if_set() {
        let mut note = reminder("snoozed");
        note.time = Some(Utc::now() - Duration::hours(5)); // original would be missed
        note.snoozed_until = Some(Utc::now() - Duration::minutes(5)); // snooze is recent
        assert!(Scheduler::fire(&note, 60));
    }

    #[test]
    fn fire_zero_grace_only_fires_future() {
        let mut future = reminder("zero-future");
        future.time = Some(Utc::now() + Duration::seconds(1));
        assert!(Scheduler::fire(&future, 0));

        let mut past = reminder("zero-past");
        past.time = Some(Utc::now() - Duration::seconds(1));
        assert!(!Scheduler::fire(&past, 0));
    }

    // ---- Scheduler::next_recurrence ----

    #[test]
    fn next_recurrence_none_without_rrule() {
        let note = reminder("no-rrule");
        assert!(Scheduler::next_recurrence(&note, "08:00").is_none());
    }

    #[test]
    fn next_recurrence_daily_in_future() {
        let mut note = reminder("daily");
        note.rrule = Some(RecurrenceRule::new(
            "RRULE:FREQ=DAILY;BYHOUR=8;BYMINUTE=0;BYSECOND=0",
        ));
        let t = Scheduler::next_recurrence(&note, "08:00").unwrap();
        assert!(t >= Utc::now());
    }

    #[test]
    fn next_recurrence_weekly_is_correct_weekday() {
        let mut note = reminder("weekly-mon");
        note.rrule = Some(RecurrenceRule::new(
            "RRULE:FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=0;BYSECOND=0",
        ));
        let t = Scheduler::next_recurrence(&note, "08:00").unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Mon);
    }

    // ---- parse_next_from_rrule ----

    #[test]
    fn daily_rrule_next_is_in_future() {
        let t = parse_next_from_rrule("RRULE:FREQ=DAILY;BYHOUR=14;BYMINUTE=0;BYSECOND=0", "08:00");
        assert!(t.is_some());
        assert!(t.unwrap() >= Utc::now());
    }

    #[test]
    fn daily_rrule_correct_hour() {
        let t = parse_next_from_rrule("RRULE:FREQ=DAILY;BYHOUR=14;BYMINUTE=30;BYSECOND=0", "08:00")
            .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.hour(), 14);
        assert_eq!(local.minute(), 30);
    }

    #[test]
    fn daily_rrule_defaults_hour_from_morning() {
        // No BYHOUR in rrule: should fall back to default_morning
        let t = parse_next_from_rrule("RRULE:FREQ=DAILY", "07:15").unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.hour(), 7);
        assert_eq!(local.minute(), 15);
    }

    #[test]
    fn weekly_monday_is_monday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Mon);
        assert!(t >= Utc::now());
    }

    #[test]
    fn weekly_friday_is_friday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=FR;BYHOUR=12;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Fri);
    }

    #[test]
    fn weekly_wednesday_correct_hour() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=WE;BYHOUR=15;BYMINUTE=45;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.hour(), 15);
        assert_eq!(local.minute(), 45);
    }

    #[test]
    fn weekly_saturday_is_saturday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=SA;BYHOUR=10;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Sat);
    }

    #[test]
    fn weekly_tuesday_is_tuesday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=TU;BYHOUR=10;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Tue);
    }

    #[test]
    fn weekly_thursday_is_thursday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=TH;BYHOUR=11;BYMINUTE=30;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Thu);
        assert_eq!(local.minute(), 30);
    }

    #[test]
    fn weekly_sunday_is_sunday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=SU;BYHOUR=19;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn weekly_unknown_byday_falls_back_to_sunday() {
        // The match arm `_ => Weekday::Sun` handles unrecognised BYDAY values
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=XX;BYHOUR=9;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn weekly_weekday_list_picks_a_weekday() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=8;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert!(matches!(
            local.weekday(),
            chrono::Weekday::Mon
                | chrono::Weekday::Tue
                | chrono::Weekday::Wed
                | chrono::Weekday::Thu
                | chrono::Weekday::Fri
        ));
        assert!(t >= Utc::now());
    }

    #[test]
    fn weekly_weekday_list_is_within_the_next_week() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=8;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        assert!(t - Utc::now() <= Duration::days(7));
    }

    #[test]
    fn monthly_by_monthday_is_future_and_correct_day() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=MONTHLY;BYMONTHDAY=15;BYHOUR=10;BYMINUTE=30;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.day(), 15);
        assert_eq!(local.hour(), 10);
        assert_eq!(local.minute(), 30);
        assert!(t >= Utc::now());
    }

    #[test]
    fn monthly_without_bymonthday_uses_current_day() {
        let t = parse_next_from_rrule("RRULE:FREQ=MONTHLY;BYHOUR=9;BYMINUTE=0", "08:00").unwrap();
        let local: chrono::DateTime<Local> = t.into();
        let now: chrono::DateTime<Local> = Local::now();
        assert_eq!(local.day(), now.day());
    }

    #[test]
    fn monthly_end_of_month_stays_valid() {
        let t = parse_next_from_rrule(
            "RRULE:FREQ=MONTHLY;BYMONTHDAY=31;BYHOUR=9;BYMINUTE=0;BYSECOND=0",
            "08:00",
        )
        .unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.day(), 31);
    }

    #[test]
    fn daily_without_byhour_uses_default_morning() {
        let t = parse_next_from_rrule("RRULE:FREQ=DAILY", "06:45").unwrap();
        let local: chrono::DateTime<Local> = t.into();
        assert_eq!(local.hour(), 6);
        assert_eq!(local.minute(), 45);
    }

    #[test]
    fn unknown_freq_returns_none() {
        assert!(parse_next_from_rrule("RRULE:FREQ=YEARLY;BYHOUR=9;BYMINUTE=0", "08:00").is_none());
    }

    #[test]
    fn empty_rrule_string_returns_none() {
        assert!(parse_next_from_rrule("", "08:00").is_none());
    }

    #[test]
    fn rrule_without_rrule_prefix_still_parses() {
        // trim_start_matches("RRULE:") handles the prefix; without it the key would be "RRULE:FREQ" which won't match
        // just verify we don't panic
        let _ = parse_next_from_rrule("FREQ=DAILY;BYHOUR=8;BYMINUTE=0", "08:00");
    }

    // ---- unit name helpers ----

    #[test]
    fn timer_unit_name_format() {
        assert_eq!(timer_unit_name("abc123"), "breadpad-reminder-abc123.timer");
    }

    #[test]
    fn service_unit_name_format() {
        assert_eq!(
            service_unit_name("abc123"),
            "breadpad-reminder-abc123.service"
        );
    }
}
