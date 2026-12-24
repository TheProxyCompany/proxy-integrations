# messages_send

Send or propose one message through Messages on this Mac. By default the person reviews the destination, text, and any attachment in Proxy before delivery.

- `recipient`: phone number, email address, or an existing chat from `messages_list_chats`.
- `text`: optional, up to 10,000 characters. A message without text requires an attachment.
- `attachment_path`: optional absolute path to one readable JPEG, PNG, GIF, MP4, or MOV file, up to 20,000,000 bytes. Proxy snapshots the file before delivery; editing or deleting the original does not change the sent or reviewed content.

By default, a call stages a pending Move and returns `status: "pending"`, `sent: false`, and `move_id`. Do not submit it again; approval sends the reviewed snapshot to the reviewed destination. Group chats and automated background habits always stage a Move for explicit human review even when `Agent Send Text` is enabled. When `Agent Send Text` is enabled on this Mac, interactive local 1-on-1 calls deliver immediately and return `sent: true` (or `sent: false` if unconfirmed) along with the full delivery receipt. A delivery that Messages cannot confirm is recorded as unconfirmed and is not automatically retried.
