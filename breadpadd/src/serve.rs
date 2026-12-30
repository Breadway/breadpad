//! One JSON request on each line, and one JSON answer to each. Notes are never
//! logged.

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Condvar, Mutex},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use breadpad_shared::{
    config::Config,
    parser::parse_rule_based,
    scheduler::{Scheduler, snooze},
    store::Store,
    types::{Note, NoteType, RecurrenceRule},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::reminders::Timers;

/// Goes up only when an old client could no longer work with it.
const PROTOCOL: u32 = 1;
/// Longer than any note that a person writes.
const LONGEST: u64 = 1024 * 1024;
const IDLE: Duration = Duration::from_secs(10);

/// How long a reminder waits for a panel that is still starting.
const PATIENCE: Duration = Duration::from_secs(10);

/// The panels that show reminders. Each has a connection that stays open.
#[derive(Default)]
pub struct Followers {
    all: Mutex<Vec<UnixStream>>,
    came: Condvar,
}

impl Followers {
    fn add(&self, stream: UnixStream) {
        self.all.lock().unwrap_or_else(|e| e.into_inner()).push(stream);
        self.came.notify_all();
    }

    /// Returns how many were told. One that is gone is forgotten.
    fn tell(&self, what: &Value, patience: Duration) -> usize {
        let line = format!("{what}\n");
        let all = self.all.lock().unwrap_or_else(|e| e.into_inner());
        let told = self.came.wait_timeout_while(all, patience, |all| {
            all.retain_mut(|stream| stream.write_all(line.as_bytes()).is_ok());
            all.is_empty()
        });
        told.unwrap_or_else(|e| e.into_inner()).0.len()
    }
}

/// Only Knead has a panel that will come if it is not there yet.
fn patience() -> Duration {
    if std::env::var_os("KNEAD_SOCKET").is_some() {
        PATIENCE
    } else {
        Duration::ZERO
    }
}

/// What a panel needs to show a reminder.
fn due(note: &Note, at: DateTime<Utc>, cfg: &Config) -> Value {
    let snooze = cfg.settings.snooze_options.iter().filter_map(|key| {
        let (label, until) = snooze(key, &cfg.reminders.default_morning)?;
        Some(json!({ "label": label, "until": until }))
    });
    json!({ "event": "due", "note": note, "at": at, "snooze": snooze.collect::<Vec<_>>() })
}

/// Call only while holding the lock: an old socket is replaced.
pub fn bind(path: &Path) -> Result<UnixListener> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub fn run(listener: &UnixListener, store: &Store, timers: &dyn Timers) {
    let followers = Followers::default();
    let followers = &followers;
    thread::scope(|scope| {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let store = store.clone();
                    scope.spawn(move || drop(talk(stream, &store, timers, followers)));
                }
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
    });
}

fn talk(
    mut stream: UnixStream,
    store: &Store,
    timers: &dyn Timers,
    followers: &Followers,
) -> io::Result<()> {
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(IDLE))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    loop {
        let mut line = Vec::new();
        reader.by_ref().take(LONGEST).read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(());
        }
        let whole = line.ends_with(b"\n") || (line.len() as u64) < LONGEST;
        let request = serde_json::from_slice::<Value>(&line);
        if request.as_ref().is_ok_and(|r| r["type"] == "follow") {
            stream.write_all(b"{\"ok\":true}\n")?;
            followers.add(stream);
            return Ok(());
        }
        let said = match request {
            Ok(request) if whole => Config::load().and_then(|cfg| {
                let store = store.clone().with_calendar_if_enabled(&cfg);
                answer(&request, &store, &cfg, timers, followers)
            }),
            _ => Err(anyhow::anyhow!("this is not a request")),
        };
        let said = said.unwrap_or_else(|why| json!({ "ok": false, "error": format!("{why:#}") }));
        stream.write_all(format!("{said}\n").as_bytes())?;
        if !whole {
            return Ok(());
        }
    }
}

fn time(value: &Value) -> Result<Option<DateTime<Utc>>> {
    match value {
        Value::Null => Ok(None),
        value => {
            let text = value.as_str().context("a time has to be text")?;
            let time = DateTime::parse_from_rfc3339(text).context("a time has to be as in RFC 3339")?;
            Ok(Some(time.with_timezone(&Utc)))
        }
    }
}

/// Take over the fields that the request has, and leave the others.
fn fill(note: &mut Note, request: &Value, morning: &str) -> Result<()> {
    let has = |name: &str| request.get(name);
    if let Some(body) = has("body") {
        note.body = body.as_str().context("\"body\" has to be text")?.to_owned();
    }
    if let Some(kind) = has("kind") {
        note.note_type = NoteType::from_str(kind.as_str().context("\"kind\" has to be text")?);
    }
    if let Some(at) = has("time") {
        (note.time, note.snoozed_until) = (time(at)?, None);
    }
    if let Some(rule) = has("rrule") {
        note.rrule = rule.as_str().filter(|r| !r.is_empty()).map(RecurrenceRule::new);
    }
    if note.rrule.is_some() && note.time.is_none() {
        note.time = Scheduler::next_recurrence(note, morning);
    }
    if note.body.trim().is_empty() {
        bail!("a note cannot be empty");
    }
    Ok(())
}

/// The timer that belongs to the note as it is now. The note is saved by then,
/// so a problem with the timer is told next to it.
fn remind(note: &Note, timers: &dyn Timers) -> Value {
    if note.done || note.effective_time().is_none_or(|t| t <= Utc::now()) {
        timers.cancel(&note.id);
        return json!({ "ok": true, "note": note });
    }
    match timers.set(note) {
        Ok(()) => json!({ "ok": true, "note": note }),
        Err(why) => json!({ "ok": true, "note": note, "warning": format!("The reminder is not set: {why:#}") }),
    }
}

fn answer(
    request: &Value,
    store: &Store,
    cfg: &Config,
    timers: &dyn Timers,
    followers: &Followers,
) -> Result<Value> {
    let morning = &cfg.reminders.default_morning;
    let find = || {
        let id = request["id"].as_str().context("\"id\" is missing")?;
        store.get_by_id(id)?.context("there is no such note")
    };
    let text = || request["text"].as_str().context("\"text\" is missing");
    match request["type"].as_str().unwrap_or_default() {
        "hello" => Ok(json!({ "ok": true, "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") })),
        "list" => Ok(json!({ "ok": true, "notes": store.load_all()? })),
        "archive" => Ok(json!({ "ok": true, "notes": store.load_archive()? })),
        // What would become of a text, without keeping it.
        "read" => {
            let read = parse_rule_based(text()?, morning);
            let rule = read.rrule.as_ref().map(RecurrenceRule::as_str);
            Ok(json!({ "ok": true, "body": read.body, "kind": read.note_type, "time": read.time, "rrule": rule }))
        }
        "add" => {
            let text = text()?;
            let read = parse_rule_based(text, morning);
            let body = if read.body.trim().is_empty() { text.trim().to_owned() } else { read.body };
            let mut note = Note::new(body, read.note_type, None);
            (note.time, note.rrule) = (read.time, read.rrule);
            fill(&mut note, request, morning)?;
            store.save_note(&note)?;
            Ok(remind(&note, timers))
        }
        "change" => {
            let mut note = find()?;
            fill(&mut note, request, morning)?;
            store.update_note(&note)?;
            Ok(remind(&note, timers))
        }
        "done" => {
            let mut note = find()?;
            if request["done"].as_bool().unwrap_or(true) {
                note.mark_done();
            } else {
                (note.done, note.completed) = (false, None);
            }
            store.update_note(&note)?;
            Ok(remind(&note, timers))
        }
        "snooze" => {
            let mut note = find()?;
            note.snoozed_until = Some(time(&request["until"])?.context("\"until\" is missing")?);
            store.update_note(&note)?;
            Ok(remind(&note, timers))
        }
        // From `breadpad fire`, which shows it itself if nobody here does.
        "due" => {
            let note = find()?;
            let at = time(&request["at"])?.or(note.effective_time());
            let what = due(&note, at.unwrap_or_else(Utc::now), cfg);
            Ok(json!({ "ok": true, "shown": followers.tell(&what, patience()) }))
        }
        "delete" => {
            let note = find()?;
            store.delete_note(&note.id)?;
            timers.cancel(&note.id);
            Ok(json!({ "ok": true }))
        }
        _ => bail!("there is no such request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Noted(Mutex<Vec<String>>);

    impl Timers for Noted {
        fn set(&self, _: &Note) -> Result<()> {
            self.0.lock().unwrap().push("set".into());
            Ok(())
        }
        fn cancel(&self, _: &str) {
            self.0.lock().unwrap().push("cancel".into());
        }
    }

    #[test]
    fn those_that_follow_are_told() {
        let note = Note::new("tea".into(), NoteType::Reminder, None);
        let what = due(&note, Utc::now(), &Config::default());
        assert_eq!(what["note"]["body"], "tea");
        assert_eq!(what["snooze"][0]["label"], "15 minutes");
        assert_eq!(what["snooze"].as_array().unwrap().len(), 3);

        let followers = Followers::default();
        assert_eq!(followers.tell(&what, Duration::ZERO), 0);
        let (gone, stream) = UnixStream::pair().unwrap();
        followers.add(stream);
        drop(gone);
        assert_eq!(followers.tell(&what, Duration::ZERO), 0);

        // One that comes a little later still gets it.
        let (panel, stream) = UnixStream::pair().unwrap();
        thread::scope(|scope| {
            let told = scope.spawn(|| followers.tell(&what, Duration::from_secs(20)));
            thread::sleep(Duration::from_millis(50));
            followers.add(stream);
            assert_eq!(told.join().unwrap(), 1);
        });
        let mut line = String::new();
        BufReader::new(panel).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), what);
    }

    #[test]
    fn a_note_from_beginning_to_end() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::from_dir(folder.path()).unwrap();
        let (cfg, timers) = (Config::default(), Noted::default());
        let ask = |request: Value| answer(&request, &store, &cfg, &timers, &Followers::default());
        let last = || timers.0.lock().unwrap().last().cloned().unwrap_or_default();

        assert_eq!(ask(json!({ "type": "hello" })).unwrap()["protocol"], 1);
        let read = ask(json!({ "type": "read", "text": "call mum tomorrow at 9am" })).unwrap();
        assert_eq!(read["kind"], "reminder");
        assert!(store.load_all().unwrap().is_empty());

        let added = ask(json!({ "type": "add", "text": "call mum tomorrow at 9am" })).unwrap();
        let id = &added["note"]["id"];
        assert_eq!((&added["note"]["time"], last().as_str()), (&read["time"], "set"));

        // Only what is given changes, and nothing means no time.
        let changed = ask(json!({ "type": "change", "id": id, "body": "call dad", "time": null })).unwrap();
        assert_eq!(changed["note"]["body"], "call dad");
        assert_eq!((&changed["note"]["type"], &changed["note"]["time"]), (&json!("reminder"), &Value::Null));
        assert_eq!(last(), "cancel");

        let until = Utc::now() + chrono::Duration::hours(1);
        ask(json!({ "type": "snooze", "id": id, "until": until.to_rfc3339() })).unwrap();
        assert_eq!(last(), "set");
        ask(json!({ "type": "done", "id": id })).unwrap();
        assert_eq!(last(), "cancel");
        ask(json!({ "type": "done", "id": id, "done": false })).unwrap();
        assert_eq!(last(), "set");

        for wrong in [
            json!({ "type": "change", "id": id, "time": "soon" }),
            json!({ "type": "change", "id": id, "body": " " }),
            json!({ "type": "done", "id": "nobody" }),
            json!({ "type": "add" }),
            json!({ "type": "later" }),
        ] {
            assert!(ask(wrong.clone()).is_err(), "{wrong}");
        }
        ask(json!({ "type": "delete", "id": id })).unwrap();
        assert!(ask(json!({ "type": "list" })).unwrap()["notes"].as_array().unwrap().is_empty());
    }
}
