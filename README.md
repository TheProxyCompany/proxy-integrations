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

## Window targeting on macOS

On `/mcp/computer`, `locate` returns candidate coordinates without sending input.
For example, `{"window_id":42,"targets":["Search","Settings","Search"]}`
uses one window image and asks the configured local vision model each distinct
question once. Results stay in request order. Coordinates run from 0 to 1000
across the captured canvas, including visible portions of overhanging owned
popups. Cropping the search with `region_norm` does not change that space.

`move_cursor` parks the session cursor on an accessibility element, a described
target, or a `coordinate` pair. A subsequent `left_click`, `right_click`, or
`double_click` with no target acts at that parked point. If the window moves,
resizes, or the popup canvas changes size, park again. To reveal a hover
control, move to its row first, then locate it on the updated window. A posted
hover is not proof the app reacted.
No match or multiple distinct matches send no click: narrow the region or park
on an explicitly chosen candidate. Ambient perception lives on `/mcp/omni`.

`click` and `computer_point` remain incoming aliases. Native Rego policies see
`click` and `locate`. A YAML or manifest grant for `left_click` does not grant
the broader legacy `click` interface; denying either spelling blocks both.

The crate is MIT licensed. See `NOTICE` for attribution of the typedstream
message-body parser.
