//! Reminders are timers of systemd that are gone after a restart. This sets
//! them again at login.

use std::{fs, path::Path, process::Command};

use anyhow::Result;
use breadpad_shared::{config::Config, scheduler::Scheduler, store::Store, types::Note};
use chrono::{DateTime, Duration, Utc};

/// What sets the timers, so that tests set none.
pub trait Timers: Sync {
    fn set(&self, note: &Note) -> Result<()>;
    fn cancel(&self, id: &str);
}

pub struct Systemd;

impl Timers for Systemd {
    fn set(&self, note: &Note) -> Result<()> {
        // One that is there already would make the new one fail.
        self.cancel(&note.id);
        Scheduler::schedule(note)
    }

    fn cancel(&self, id: &str) {
        for end in ["timer", "service"] {
            let unit = format!("breadpad-reminder-{id}.{end}");
            // It is quiet about units that are not there.
            let _ = Command::new("systemctl").args(["--user", "--quiet", "stop", &unit]).output();
        }
    }
}

#[derive(Debug, PartialEq)]
enum Todo {
    Nothing,
    /// Set the timer for the time it has.
    Set,
    /// It was due while the computer was off.
    Show,
    /// It was due too long ago, but it comes again.
    Next(DateTime<Utc>),
}

fn todo(note: &Note, cfg: &Config, booted: DateTime<Utc>, now: DateTime<Utc>) -> Todo {
    let Some(due) = note.effective_time().filter(|_| !note.done) else {
        return Todo::Nothing;
    };
    if due > now {
        return Todo::Set;
    }
    if due < booted && now - due <= Duration::minutes(cfg.reminders.missed_grace_minutes) {
        return Todo::Show;
    }
    Scheduler::next_recurrence(note, &cfg.reminders.default_morning).map_or(Todo::Nothing, Todo::Next)
}

fn booted() -> Option<DateTime<Utc>> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().find_map(|l| l.strip_prefix("btime "))?;
    DateTime::from_timestamp(line.trim().parse().ok()?, 0)
}

fn has_timer(id: &str) -> bool {
    let unit = format!("breadpad-reminder-{id}.timer");
    let said = Command::new("systemctl").args(["--user", "--quiet", "is-active", &unit]).status();
    said.is_ok_and(|s| s.success())
}

pub fn set_again(store: &Store, cfg: &Config, runtime: &Path) -> Result<()> {
    // Once for each login, or a restart of this program would show them twice.
    let mark = runtime.join("breadpad-missed-shown");
    let first = !mark.exists();
    fs::write(&mark, "")?;
    let booted = booted().filter(|_| first).unwrap_or(DateTime::<Utc>::MIN_UTC);
    for mut note in store.load_all()? {
        let what = todo(&note, cfg, booted, Utc::now());
        let done = match what {
            Todo::Nothing => continue,
            Todo::Set if has_timer(&note.id) => continue,
            Todo::Set => Systemd.set(&note),
            // The program that shows them also sets the next time.
            Todo::Show => Command::new("breadpad").args(["fire", &note.id]).spawn().map(drop).map_err(Into::into),
            Todo::Next(next) => {
                (note.time, note.snoozed_until) = (Some(next), None);
                store.update_note(&note).and_then(|()| Systemd.set(&note))
            }
        };
        match done {
            Ok(()) => tracing::info!("reminder {} is set again", note.id),
            Err(e) => tracing::error!("reminder {}: {e:#}", note.id),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use breadpad_shared::types::{NoteType, RecurrenceRule};

    #[test]
    fn only_what_was_missed_while_off_is_shown() {
        let (now, cfg) = (Utc::now(), Config::default());
        let booted = now - Duration::minutes(10);
        let mut note = Note::new("tea".into(), NoteType::Reminder, None);
        let mut at = |minutes: i64| {
            note.time = Some(now + Duration::minutes(minutes));
            todo(&note, &cfg, booted, now)
        };
        assert_eq!(at(5), Todo::Set);
        assert_eq!(at(-20), Todo::Show);
        // The computer was on, so it was shown.
        assert_eq!(at(-5), Todo::Nothing);
        // Longer ago than the grace time.
        assert_eq!(at(-90), Todo::Nothing);
        note.rrule = Some(RecurrenceRule::new("RRULE:FREQ=DAILY;BYHOUR=8;BYMINUTE=0"));
        assert!(matches!(todo(&note, &cfg, booted, now), Todo::Next(next) if next > now));
        note.mark_done();
        assert_eq!(todo(&note, &cfg, booted, now), Todo::Nothing);
    }
}
