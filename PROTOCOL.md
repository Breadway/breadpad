# The local interface

`breadpadd` answers on `$XDG_RUNTIME_DIR/breadpad.sock`, for bread-shell and any
other panel. The socket is only for its owner. Send one JSON object on each line,
and read one line for each. A connection can be used again, and is closed after
10 seconds without a request.

| Request | Answer, besides `"ok": true` |
|---|---|
| `{"type":"hello"}` | `protocol`, now 1, and `version` |
| `{"type":"list"}`, `{"type":"archive"}` | `notes` |
| `{"type":"read","text":"tea in 5 minutes"}` | `body`, `kind`, `time` and `rrule`. Nothing is kept |
| `{"type":"add","text":"..."}` | `note`. Any field of `change` wins over what was read in the text |
| `{"type":"change","id":"...","body":"...","kind":"todo","time":null,"rrule":null}` | `note`. Fields that are left out stay |
| `{"type":"done","id":"...","done":true}` | `note` |
| `{"type":"snooze","id":"...","until":"..."}` | `note` |
| `{"type":"delete","id":"..."}` | |
| `{"type":"follow"}` | Then a line for each reminder that goes off, for as long as the connection is open |

After `follow`, a reminder that goes off comes as
`{"event":"due","note":{},"at":"...","snooze":[{"label":"1 hour","until":"..."}]}`.
Whoever follows has to show it, since breadpad's own window then stays away. A
note that repeats has its next `time` already, and `at` is when it was due.

A note is as it is in `notes.jsonl`, where its kind is called `type`. Times are
as in RFC 3339, such as `2026-12-30T09:00:00Z`.

If something is wrong the answer is `{"ok":false,"error":"..."}`. A `warning`
next to a `note` means that the note is kept, but its reminder is not set.

New requests and fields may be added at any time, so ignore what you do not
know. `protocol` only goes up when an old client could no longer work. Do not
write to `notes.jsonl` yourself.
