use super::*;

pub(super) fn query_messages(
    conn: &Connection,
    query: &MessageQuery,
    contacts: &ContactMap,
) -> Result<Vec<MessageRecord>, MessagesError> {
    let (mut sql, mut values) = message_select(conn, query);
    push_page(
        &mut sql,
        &mut values,
        bounded_limit(query.limit),
        query.offset,
    );
    load_messages(conn, &sql, values, contacts)
}

/// Rows whose plain text, subject, or typedstream body may contain the term.
/// The typedstream check is a prefilter over the raw blob, so callers confirm
/// each row against the decoded text before returning it.
pub(super) fn search_candidates(
    conn: &Connection,
    query: &MessageQuery,
    contacts: &ContactMap,
    term: &str,
    limit: usize,
    offset: usize,
) -> Result<(Vec<MessageRecord>, usize), MessagesError> {
    let (mut sql, mut values) = message_select(conn, query);
    push_text_match(&mut sql, &mut values, term);
    push_page(&mut sql, &mut values, limit, offset);
    load_messages_counted(conn, &sql, values, contacts)
}

fn message_select(conn: &Connection, query: &MessageQuery) -> (String, Vec<SqlValue>) {
    let originator_guid_expr = if has_column(conn, "message", "thread_originator_guid") {
        "NULLIF(m.thread_originator_guid, '')"
    } else {
        "NULL"
    };
    let originator_part_expr = if has_column(conn, "message", "thread_originator_part") {
        "NULLIF(m.thread_originator_part, '')"
    } else {
        "NULL"
    };
    let mut sql = format!(
        r#"SELECT m.ROWID, COALESCE(NULLIF(m.guid, ''), 'message-' || m.ROWID),
                  m.date, m.text, m.attributedBody, m.is_from_me,
                  NULLIF(h.id, ''), NULLIF(m.service, ''), NULLIF(m.subject, ''),
                  COALESCE(NULLIF(c.guid, ''), NULLIF(c.chat_identifier, ''), 'chat-' || c.ROWID),
                  NULLIF(c.chat_identifier, ''), NULLIF(c.display_name, ''),
                  (SELECT COUNT(*) FROM chat_handle_join chj WHERE chj.chat_id = c.ROWID),
                  NULLIF(m.associated_message_guid, ''), m.associated_message_type,
                  NULLIF(m.associated_message_emoji, ''),
                  {originator_guid_expr}, {originator_part_expr}
           FROM message m
           JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
           JOIN chat c ON c.ROWID = cmj.chat_id
           LEFT JOIN handle h ON h.ROWID = m.handle_id
           WHERE 1 = 1"#,
    );
    let mut values = Vec::<SqlValue>::new();

    if let Some(chat) = normalized(query.chat.as_deref()) {
        sql.push_str(" AND (c.guid = ? OR c.chat_identifier = ? OR c.room_name = ?)");
        values.extend([
            SqlValue::Text(chat.to_string()),
            SqlValue::Text(chat.to_string()),
            SqlValue::Text(chat.to_string()),
        ]);
    }
    if let Some(handle) = normalized(query.handle.as_deref()) {
        let digits: String = handle.chars().filter(char::is_ascii_digit).collect();
        sql.push_str(" AND (LOWER(h.id) = LOWER(?)");
        values.push(SqlValue::Text(handle.to_string()));
        if digits.len() >= 7 {
            sql.push_str(" OR REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(h.id, '+', ''), '-', ''), '(', ''), ')', ''), ' ', '') LIKE ?");
            values.push(SqlValue::Text(format!("%{digits}")));
        }
        sql.push(')');
    }
    if let Some(since) = query.since {
        sql.push_str(&format!(" AND {} >= ?", normalized_date_sql("m.date")));
        values.push(SqlValue::Integer(to_apple_nanoseconds(since)));
    }
    if let Some(until) = query.until {
        sql.push_str(&format!(" AND {} < ?", normalized_date_sql("m.date")));
        values.push(SqlValue::Integer(to_apple_nanoseconds(until)));
    }
    (sql, values)
}

fn push_text_match(sql: &mut String, values: &mut Vec<SqlValue>, term: &str) {
    // SQLite's LOWER folds ASCII only, so the prefilter folds with the same
    // Unicode lowercase the in-memory confirmation uses. A needle that folds
    // differently than the raw term still matches the raw column too.
    let needle = term.trim().to_lowercase();
    sql.push_str(concat!(
        " AND (INSTR(PROXY_CASEFOLD(COALESCE(m.text, '')), ?) > 0",
        " OR INSTR(COALESCE(m.text, ''), ?) > 0",
        " OR INSTR(PROXY_CASEFOLD(COALESCE(m.subject, '')), ?) > 0",
        " OR INSTR(COALESCE(m.subject, ''), ?) > 0",
        " OR (COALESCE(m.text, '') = ''",
        " AND (INSTR(PROXY_ATTRIBUTED_CASEFOLD(m.attributedBody), ?) > 0",
        " OR INSTR(CAST(m.attributedBody AS TEXT), ?) > 0)))",
    ));
    for value in [
        needle.clone(),
        term.trim().to_string(),
        needle.clone(),
        term.trim().to_string(),
        needle.clone(),
        term.trim().to_string(),
    ] {
        values.push(SqlValue::Text(value));
    }
}

fn push_page(sql: &mut String, values: &mut Vec<SqlValue>, limit: usize, offset: usize) {
    // Historical databases mix Apple seconds and nanoseconds in m.date.
    // Normalize like the since/until filters before ordering.
    let ordered_date = normalized_date_sql("m.date");
    sql.push_str(&format!(
        " ORDER BY {ordered_date} DESC, m.ROWID DESC LIMIT ? OFFSET ?"
    ));
    values.push(SqlValue::Integer(limit as i64));
    values.push(SqlValue::Integer(offset as i64));
}

fn load_messages(
    conn: &Connection,
    sql: &str,
    values: Vec<SqlValue>,
    contacts: &ContactMap,
) -> Result<Vec<MessageRecord>, MessagesError> {
    Ok(load_messages_counted(conn, sql, values, contacts)?.0)
}

/// Returns the deduplicated messages and the raw row count before dedupe.
/// Callers that page through SQL rows advance their cursor by the raw count,
/// because SQL LIMIT/OFFSET counts joined rows, not deduplicated messages.
fn load_messages_counted(
    conn: &Connection,
    sql: &str,
    values: Vec<SqlValue>,
    contacts: &ContactMap,
) -> Result<(Vec<MessageRecord>, usize), MessagesError> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut messages = Vec::new();
    let mut seen = HashSet::new();
    let mut fetched = 0usize;
    while let Some(row) = rows.next()? {
        fetched += 1;
        let row_id: i64 = row.get(0)?;
        let guid: String = row.get(1)?;
        if !seen.insert(guid.clone()) {
            continue;
        }
        let raw_date: Option<i64> = row.get(2)?;
        let plain_text: Option<String> = row.get(3)?;
        let attributed: Option<Vec<u8>> = row.get(4)?;
        let sender: Option<String> = row.get(6)?;
        let sender_name = sender
            .as_deref()
            .and_then(|handle| contacts.resolve(handle));
        let chat_guid: String = row.get(9)?;
        let participant_count: usize = row.get::<_, i64>(12)?.max(0) as usize;
        let associated_guid: Option<String> = row.get(13)?;
        let associated_type: Option<i64> = row.get(14)?;
        let associated_emoji: Option<String> = row.get(15)?;
        let reply_to_guid: Option<String> = row.get(16)?;
        let _thread_originator_part: Option<String> = row.get(17)?;
        let mentions = attributed
            .as_deref()
            .map(extract_attributed_mentions)
            .unwrap_or_default()
            .into_iter()
            .map(|handle| {
                let name = contacts.resolve(&handle);
                Mention { handle, name }
            })
            .collect();
        messages.push(MessageRecord {
            row_id,
            guid,
            is_group: is_group_chat(&chat_guid, participant_count),
            chat_guid,
            chat_identifier: row.get(10)?,
            chat_display_name: row.get(11)?,
            sender,
            sender_name,
            service: row.get(7)?,
            is_from_me: row.get::<_, i64>(5)? != 0,
            sent_at: raw_date.and_then(apple_timestamp_rfc3339),
            subject: row.get(8)?,
            text: plain_text
                .filter(|text| !text.is_empty())
                .or_else(|| attributed.as_deref().and_then(extract_attributed_body))
                .unwrap_or_default(),
            reply_to_guid,
            reply_to: None,
            mentions,
            reaction: reaction(associated_guid, associated_type, associated_emoji),
            reactions: Vec::new(),
            attachments: Vec::new(),
        });
    }
    drop(rows);
    drop(statement);

    let message_ids = messages
        .iter()
        .map(|message| message.row_id)
        .collect::<Vec<_>>();
    let mut attachments = attachments_by_message(conn, &message_ids)?;

    let reply_guids = messages
        .iter()
        .filter_map(|message| message.reply_to_guid.as_deref())
        .map(|guid| canonical_message_guid(guid).to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let replies = replies_by_guid(conn, &reply_guids, contacts)?;

    let message_guids = messages
        .iter()
        .map(|message| message.guid.clone())
        .collect::<Vec<_>>();
    let mut applied_reactions = reactions_by_target_guid(conn, &message_guids, contacts)?;

    for message in &mut messages {
        message.attachments = attachments.remove(&message.row_id).unwrap_or_default();
        if let Some(reply_guid) = message.reply_to_guid.as_deref() {
            let target_guid = canonical_message_guid(reply_guid);
            message.reply_to = replies.get(target_guid).cloned();
        }
        message.reactions = applied_reactions.remove(&message.guid).unwrap_or_default();
    }
    Ok((messages, fetched))
}

fn canonical_message_guid(raw: &str) -> &str {
    let trimmed = raw.trim();
    let after_slash = trimmed.rsplit_once('/').map_or(trimmed, |(_, tail)| tail);
    after_slash.strip_prefix("bp:").unwrap_or(after_slash)
}

fn replies_by_guid(
    conn: &Connection,
    guids: &[String],
    contacts: &ContactMap,
) -> Result<HashMap<String, ReplySummary>, MessagesError> {
    if guids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", guids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        r#"SELECT m.ROWID, COALESCE(NULLIF(m.guid, ''), 'message-' || m.ROWID),
                  m.text, m.attributedBody, NULLIF(h.id, ''), COALESCE(m.is_from_me, 0)
           FROM message m
           LEFT JOIN handle h ON h.ROWID = m.handle_id
           WHERE m.guid IN ({placeholders})"#
    );
    let values = guids
        .iter()
        .cloned()
        .map(SqlValue::Text)
        .collect::<Vec<_>>();
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        let row_id: i64 = row.get(0)?;
        let guid: String = row.get(1)?;
        let plain_text: Option<String> = row.get(2)?;
        let attributed: Option<Vec<u8>> = row.get(3)?;
        let sender: Option<String> = row.get(4)?;
        let is_from_me = row.get::<_, i64>(5)? != 0;
        let sender_name = sender
            .as_deref()
            .and_then(|handle| contacts.resolve(handle));
        let text = plain_text
            .filter(|text| !text.is_empty())
            .or_else(|| attributed.as_deref().and_then(extract_attributed_body))
            .unwrap_or_default();
        Ok(ReplySummary {
            row_id,
            guid,
            sender,
            sender_name,
            is_from_me,
            text,
        })
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let summary = row?;
        map.insert(summary.guid.clone(), summary);
    }
    Ok(map)
}

fn reactions_by_target_guid(
    conn: &Connection,
    target_guids: &[String],
    contacts: &ContactMap,
) -> Result<HashMap<String, Vec<AppliedReaction>>, MessagesError> {
    if target_guids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", target_guids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        r#"SELECT m.associated_message_guid,
                  m.associated_message_type,
                  NULLIF(m.associated_message_emoji, ''),
                  m.is_from_me,
                  NULLIF(h.id, '')
           FROM message m
           LEFT JOIN handle h ON h.ROWID = m.handle_id
           WHERE m.associated_message_guid IS NOT NULL
             AND m.associated_message_guid != ''
             AND ((m.associated_message_type BETWEEN 2000 AND 2006)
                  OR (m.associated_message_type BETWEEN 3000 AND 3006))
             AND REPLACE(
                   CASE
                     WHEN INSTR(m.associated_message_guid, '/') > 0
                     THEN SUBSTR(m.associated_message_guid, INSTR(m.associated_message_guid, '/') + 1)
                     ELSE m.associated_message_guid
                   END,
                   'bp:',
                   ''
                 ) IN ({placeholders})
           ORDER BY CAST(m.date AS INTEGER) ASC, m.ROWID ASC"#
    );
    let values = target_guids
        .iter()
        .cloned()
        .map(SqlValue::Text)
        .collect::<Vec<_>>();
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)? != 0,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;

    let mut grouped = HashMap::<String, Vec<AppliedReaction>>::new();
    for row in rows {
        let (raw_target, associated_type, emoji, is_from_me, sender) = row?;
        let target_guid = canonical_message_guid(&raw_target).to_string();
        let Some(parsed) = reaction(Some(target_guid.clone()), Some(associated_type), emoji) else {
            continue;
        };
        if parsed.kind == "unknown" {
            continue;
        }
        let actor_key = reaction_actor_key(sender.as_deref(), is_from_me);
        let entry_list = grouped.entry(target_guid).or_default();
        if parsed.removed {
            entry_list.retain(|existing| {
                !(reaction_actor_key(existing.sender.as_deref(), existing.is_from_me) == actor_key
                    && existing.kind == parsed.kind)
            });
        } else {
            let sender_name = sender
                .as_deref()
                .and_then(|handle| contacts.resolve(handle));
            if let Some(existing) = entry_list.iter_mut().find(|existing| {
                reaction_actor_key(existing.sender.as_deref(), existing.is_from_me) == actor_key
                    && existing.kind == parsed.kind
            }) {
                existing.emoji = parsed.emoji;
            } else {
                entry_list.push(AppliedReaction {
                    kind: parsed.kind,
                    emoji: parsed.emoji,
                    sender,
                    sender_name,
                    is_from_me,
                });
            }
        }
    }
    Ok(grouped)
}

fn reaction_actor_key(sender: Option<&str>, is_from_me: bool) -> String {
    match sender.map(str::trim).filter(|s| !s.is_empty()) {
        Some(handle) => handle.to_lowercase(),
        None if is_from_me => "__me__".to_string(),
        None => "__unknown__".to_string(),
    }
}

pub(super) fn participants_by_chat(
    conn: &Connection,
    chats: &[ChatSummary],
) -> Result<HashMap<i64, Vec<String>>, MessagesError> {
    if chats.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", chats.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT chj.chat_id, h.id FROM chat_handle_join chj JOIN handle h ON h.ROWID = chj.handle_id WHERE chj.chat_id IN ({placeholders}) ORDER BY chj.chat_id, h.id"
    );
    let ids = chats
        .iter()
        .map(|chat| SqlValue::Integer(chat.row_id))
        .collect::<Vec<_>>();
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(ids), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut participants = HashMap::<i64, Vec<String>>::new();
    for row in rows {
        let (chat_id, handle) = row?;
        participants.entry(chat_id).or_default().push(handle);
    }
    Ok(participants)
}

fn attachments_by_message(
    conn: &Connection,
    message_ids: &[i64],
) -> Result<HashMap<i64, Vec<Attachment>>, MessagesError> {
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", message_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        r#"SELECT a.ROWID, maj.message_id, a.transfer_name, a.filename,
                  a.mime_type, a.uti, a.total_bytes
           FROM message_attachment_join maj
           JOIN attachment a ON a.ROWID = maj.attachment_id
           WHERE maj.message_id IN ({placeholders})
             AND COALESCE(a.is_sticker, 0) = 0
             AND COALESCE(a.uti, '') NOT LIKE 'com.apple.messages.MSMessageExtensionBalloonPlugin:%'
             AND COALESCE(a.transfer_name, '') NOT LIKE '%.pluginPayloadAttachment'
           ORDER BY a.ROWID"#,
    );
    let values = message_ids
        .iter()
        .copied()
        .map(SqlValue::Integer)
        .collect::<Vec<_>>();
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), shape_attachment)?;
    let mut grouped = HashMap::<i64, Vec<Attachment>>::new();
    for row in rows {
        let attachment = row?;
        grouped
            .entry(attachment.message_id)
            .or_default()
            .push(attachment);
    }
    Ok(grouped)
}

pub(super) fn attachment_by_id(
    conn: &Connection,
    attachment_id: i64,
) -> Result<Option<Attachment>, MessagesError> {
    let mut statement = conn.prepare(
        r#"SELECT a.ROWID, maj.message_id, a.transfer_name, a.filename,
                  a.mime_type, a.uti, a.total_bytes
           FROM attachment a
           JOIN message_attachment_join maj ON maj.attachment_id = a.ROWID
           WHERE a.ROWID = ?1 LIMIT 1"#,
    )?;
    let mut rows = statement.query(params![attachment_id])?;
    rows.next()?
        .map(shape_attachment)
        .transpose()
        .map_err(Into::into)
}

fn shape_attachment(row: &rusqlite::Row<'_>) -> rusqlite::Result<Attachment> {
    let transfer_name: Option<String> = row.get(2)?;
    let raw_path: Option<String> = row.get(3)?;
    let path = raw_path.as_deref().map(expand_home);
    let exists = path.as_deref().is_some_and(Path::is_file);
    let database_size = row.get::<_, Option<i64>>(6)?.unwrap_or(0).max(0) as u64;
    let size_bytes = path
        .as_deref()
        .filter(|_| exists)
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|metadata| metadata.len())
        .unwrap_or(database_size);
    let filename = transfer_name.or_else(|| {
        path.as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
    });
    Ok(Attachment {
        id: row.get(0)?,
        message_id: row.get(1)?,
        filename,
        path,
        mime_type: row.get(4)?,
        uti: row.get(5)?,
        size_bytes,
        exists,
    })
}
