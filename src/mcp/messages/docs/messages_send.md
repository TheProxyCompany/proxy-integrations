# messages_send

Propose one message through Messages on this Mac. The person reviews the destination, text, and any attachment in Proxy before delivery.

- `recipient`: phone number, email address, or an existing chat from `messages_list_chats`.
- `text`: optional, up to 10,000 characters. A message without text requires an attachment.
- `attachment_path`: optional absolute path to one readable JPEG, PNG, GIF, MP4, or MOV file, up to 20,000,000 bytes. Proxy snapshots the file for review; editing or deleting the original does not change the draft.

A successful proposal returns `status: "pending"`, `sent: false`, and `move_id`. Do not submit it again. Approval sends the reviewed snapshot to the reviewed destination. A delivery that Messages cannot confirm is recorded as unconfirmed and is not automatically retried.
