# messages_send

Send user-authorized text, one local image/video, or both through the signed
macOS Proxy app. This requires the existing Send Messages authorization in
Proxy Settings. A tool schema is not proof of installed native support.

## Request

- `recipient`: required exact E.164 phone number, email, or stable chat GUID.
- `text`: optional string, at most 10,000 characters after native trimming.
  Omitted, empty, or whitespace-only text requests no text message when a valid
  attachment is supplied. Without an attachment, nonempty text is required.
  Null and non-string text values are invalid, even with an attachment.
- `attachment_path`: optional absolute path to one existing readable regular
  local JPEG, PNG, GIF, MP4, or MOV file, 1 through 20,000,000 bytes. An empty,
  null, unsupported, missing, directory, symlink, URL, or sensitive path is
  invalid. File contents are sniffed against supported media headers (JPEG/PNG
  extensions are normalized when staged); Messages enforces its media limits
  (40 million pixels and 16,384 pixels per dimension for images; playable and
  self-contained for videos). Only nonsensitive media explicitly authorized by the user
  may be attached; do not use this tool to download or upload arbitrary files.
- `group_chat`: existing exact-chat targeting flag; stable iMessage/SMS GUIDs
  also select exact chat targeting. No group fallback or recipient expansion.

Image-only request, with no caption or invisible placeholder:

```json
{"recipient":"iMessage;+;chat123","attachment_path":"/Users/example/update.png"}
```

Text-only callers remain valid. Text plus attachment requests retain the
text-first ordering. The native implementation validates the entire request
and stages validated attachment bytes before any send. Image-only requests
make only the file-send call, never an empty text-send call. Attempted media
snapshots remain private and available for asynchronous Messages import;
existing bounded cleanup behavior is unchanged.

## Results

`sent` with `delivery_status: "confirmed"` means the outgoing row (and imported
attachment under `~/Library/Messages/Attachments/` when requested) was read back
from `chat.db` with `error = 0`. Otherwise `delivery_status` is `"unconfirmed"`.
`retry_safe` remains false for every returned send result.

| Requested parts / outcome | status | text_status | attachment_status | delivery_status | success |
| --- | --- | --- | --- | --- | --- |
| Text confirmed in chat.db | sent | sent | not_requested | confirmed | true |
| Image confirmed in chat.db | sent | not_requested | sent | confirmed | true |
| Both confirmed in chat.db | sent | sent | sent | confirmed | true |
| Staging failure or confirmed failed send (single part) | not_sent | not_sent or not_requested | not_sent or not_requested | unconfirmed | false |
| Image send script error / timeout (no text) | unknown | not_requested | unknown | unconfirmed | false |
| Text send script error / timeout (image not attempted) | unknown | unknown | not_sent or not_requested | unconfirmed | false |
| Confirmation window closed or chat.db unreadable (no confirmed part) | unconfirmed | unknown or not_requested | unknown or not_requested | unconfirmed | false |
| One requested part failed, other outcome uncertain | unconfirmed | not_sent or unknown | unknown or not_sent | unconfirmed | false |
| One requested part confirmed, other failed or rejected | partial_failure | sent or not_sent | not_sent or sent | unconfirmed | false |
| One requested part confirmed, other outcome uncertain | partial_failure | sent or unknown | unknown or sent | unconfirmed | false |

Invalid request arguments and pre-send target/database errors return a tool
error. Staging failures, script errors, failed outgoing rows, and confirmation
timeouts all return a structured receipt (`success: false`) rather than
throwing. A send or confirmation error does not prove that nothing was sent.
Inspect part statuses and Messages history before any separately authorized
retry; never blindly repeat a whole multipart request.

## Rollout

Ship native image-only support before, or atomically with, this schema. Older
native media implementations still require text and cannot honor image-only
requests. The JSON bridge does not negotiate this capability. Parent must
review the combined revision, satisfy all release gates, and pin the exact
published GC revision in both `Glue/GC_REV` and `Glue/Cargo.toml`. A focused
Messages test pass does not waive unrelated full-CI failures.
