# Proxy Integrations

Native, reusable integrations for local services exposed by Proxy.

The first module is `messages`, a read-only macOS Messages database client. It
opens `~/Library/Messages/chat.db` in SQLite read-only mode, honors its live WAL,
and exposes stable chat, message, reaction, and attachment records. Contact
authorization and sending remain host responsibilities so consumers can use
their own signed macOS application and capability policy.

Reading Messages history requires Full Disk Access for the host process. The
`check_access` API reports that state without mutating Messages or its database.

```rust
use proxy_integrations::messages::{MessageQuery, MessagesStore};

let store = MessagesStore::default_for_current_user()?;
let messages = store.messages(MessageQuery::default())?;
# Ok::<(), proxy_integrations::messages::MessagesError>(())
```

The crate is MIT licensed. See `NOTICE` for attribution of the typedstream
message-body parser.

## Continuity call history

`call_history` reads the call log Continuity mirrors onto the Mac at
`~/Library/Application Support/CallHistoryDB/CallHistory.storedata`, alongside
texts, email, calendar and parties. It is read-only.

Calls are read from a private snapshot copy of the store, its write-ahead log
and its shared-memory file. The snapshot matters: on a machine whose calls had
not been checkpointed, an `immutable=1` read of the live store returned zero
calls while the log held every one of them. The live files are opened only by
`std::fs::copy`; SQLite never touches them, and the copy is deleted after the
query.

```rust
use proxy_integrations::call_history::{CallDirection, CallHistoryStore, CallQuery};

let store = CallHistoryStore::default_for_current_user()?;
let missed = store.calls(CallQuery {
    direction: Some(CallDirection::Missed),
    ..CallQuery::default()
})?;
# Ok::<(), proxy_integrations::call_history::CallHistoryError>(())
```

Every call carries the number or address, its duration in seconds, whether it
was answered, whether it originated on this device, which service carried it
(`com.apple.Telephony` for a phone call, `com.apple.FaceTime` otherwise), and
any remote participants. `ZDATE` is Core Data time, seconds from
2001-01-01T00:00:00Z, and is converted deliberately; `duration_seconds` of zero
on a missed or unanswered call is correct.

`check_access` keeps a missing store, an empty store and a denied read apart, so
a permission problem never reads as a quiet history:

| status | meaning |
| --- | --- |
| `ok` | calls were returned |
| `empty` | the store is readable and holds no calls |
| `missing` | no store exists on this Mac |
| `denied` | the store exists and this process may not read it |
| `unsupported_schema` | the file is readable but has no `ZCALLRECORD` table |

## Fused timeline

`timeline` merges calls, texts, emails and party messages into one newest-first
sequence. Sources are a list, not a hardcoded call: `ContextSource::ALL` names
them, and `TimelineAssembler::standard` takes whichever adapters the host
registered. A source that cannot answer reports its own error, so a denied read
stays visible next to the sources that did reply.

```rust
use proxy_integrations::timeline::{
    CallTimelineSource, ContextSource, MailTimelineSource, MessageTimelineSource,
    PartyTimelineSource, TimelineAssembler, TimelineRequest,
};

let assembler = TimelineAssembler::standard(
    &ContextSource::DEFAULT_ENABLED,
    vec![
        Box::new(CallTimelineSource::new(call_store)),
        Box::new(MessageTimelineSource::new(messages)),
        Box::new(MailTimelineSource::new(email)),
        Box::new(PartyTimelineSource::new(party_messages)),
    ],
);
let report = assembler.assemble(&TimelineRequest {
    contact: Some("+14155550123".into()),
    ..TimelineRequest::default()
});
# Ok::<(), Box<dyn std::error::Error>>(())
```
