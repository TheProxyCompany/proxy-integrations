Submit concrete product feedback to The Proxy Company after a short bug
interview and user approval.

Preserve the user's report verbatim in `user_report`; put your diagnosis,
observed versus expected behavior, impact, and interview findings in `details`.
Describe the shortest reproduction and include only a short relevant excerpt
from `glue.log` when it helps diagnose the issue.

Capture the visible Proxy window before navigating away with `proxy screenshot`
and pass its path as `screenshot_path`. If no path is supplied, the tool
captures the current Proxy window automatically. Set `capture_screenshot` to
false only when the user declines or capture is impossible.

Never include passwords, API keys, access tokens, unrelated private message
contents, or unrelated log data. Tell the user that the report and screenshot
leave the device, and submit only after they ask or approve. The request is
authenticated as this Proxy device and may be rate limited.

When the seat is in a shared party thread, a successful submission also writes
one tether record into that thread under the returned `feedback_id`, carrying
the device and build provenance. Show the user the returned `receipt` line.
To add a follow-up mention of earlier feedback, pass its `feedback_id` as
`follow_up_to`: nothing new is sent to the feedback service and the same
tether record is updated in place instead of a second record being added.
