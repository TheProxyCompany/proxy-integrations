# messages_send

Send or propose one message through Messages on this Mac. By default the person reviews the destination, text, and any attachment in Proxy before delivery.

- `recipient`: phone number, email address, or an existing chat from `messages_list_chats`.
- `text`: optional, up to 10,000 characters. A message without text requires an attachment.
- `attachment_path`: optional absolute path to one readable JPEG, PNG, GIF, MP4, or MOV file, up to 20,000,000 bytes. Proxy snapshots the file before delivery; editing or deleting the original does not change the sent or reviewed content.

By default, a call stages a pending Move and returns `status: "pending"`, `sent: false`, and `move_id`. Do not submit it again; approval sends the reviewed snapshot to the reviewed destination. When `Agent Send Text` is enabled on this Mac, local calls deliver immediately and return `sent: true` (or `sent: false` if unconfirmed) along with the full delivery receipt. A delivery that Messages cannot confirm is recorded as unconfirmed and is not automatically retried.

## How delivery is decided

Proxy reads the outgoing row back from `chat.db` and decides each part of the
message separately:

| Field | Meaning |
| --- | --- |
| `text_status` | `sent`, `pending`, `not_sent`, `not_requested` or `unknown` |
| `attachment_status` | `sent`, `pending`, `not_sent`, `not_requested` or `unknown` |
| `delivery_status` | `confirmed` when the row was read back, otherwise `unconfirmed` |
| `delivery_receipt` | `delivered`, `accepted` or `unavailable` |

Rules, in order:

1. `error != 0` is a failure, and so is `transfer_state = 6` on an attachment.
2. `is_sent = 1` settles the handoff. Messages inserts the row with
   `is_sent = 0`, so a row that still reads zero is reported as `pending`, never
   as sent. A probe 200 ms after a real send found `is_sent = 0` while the file
   was already sitting in the store, so a stored path settles nothing on its own.
3. An attachment is only `sent` once its transfer finished (`transfer_state` 0
   or 5, so not still uploading) and its path sits inside
   `/Library/Messages/Attachments/`, which is where Messages puts a copy it
   imported. A file that stays on its original outside path never transferred.
4. The recorded byte count is not used to identify the file. Messages
   recompresses images: a live send of a 336,438 byte photo was recorded at
   256,398 bytes on the very row that imported correctly. The file name and
   media type identify the copy.
5. When one row carries several attachments, the row takes the worst of them, so
   a file that failed is never hidden behind one that imported.
6. `delivery_receipt` never changes `success`. Messages records the peer receipt
   separately and much later: across 1,631 recorded outgoing rows the receipt
   arrived an average of about 40 minutes after the send, and up to 48 hours. A
   recipient who has delivery receipts off never produces one. Reporting those
   sends as failed would have mislabelled 1,413 real successes. Only iMessage
   records a peer receipt in this database, so a short message reports
   `unavailable` rather than promising one that cannot arrive.

Text waits up to 5 seconds to settle. A file waits a minute for the handshake
plus a second per 64 KiB it has to upload, capped at four minutes, so a 3.9 MB
video gets about two minutes. Every window is bounded.

## Attachments are staged

A file handed to Messages by its original path fails whenever Messages cannot
read that path. Every one of the 8 recorded file failures in `chat.db` kept its
original outside path with `transfer_state = 6`, while all 153 successes carry a
path inside the Messages store. Proxy therefore copies the reviewed bytes into
`Library/Messages/.proxy-staging/`, checks the copy's size, media type and
SHA-256 against the reviewed snapshot, sends that copy, and removes it once the
transfer reaches a verdict.

The staging directory is a hidden dot-directory, which looked like a possible
cause of the same failures. It is not: a live send of a file staged there
transferred and imported, rewriting its path into
`Library/Messages/Attachments/21/01/` with `transfer_state = 5`, `is_sent = 1`
and `is_delivered = 1`. The copy stays hidden so it never shows up in Finder or
a file picker.

## Links

Messages' own `send` command accepts only a file or text, so it cannot carry an
`LPLinkMetadata` payload and a bare URL arrives as plain text. The receipt says
`link_card: "text_only"` for a standalone URL so this is visible rather than
assumed. `messages::link_card` renders the card Messages would draw, using the
same `LPLinkView` path as the Messages UI, and `scripts/link-card.swift` produces
it as a PNG that can be sent as an attachment.
