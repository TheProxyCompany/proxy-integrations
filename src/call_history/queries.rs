use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection};

use super::*;

/// The store is a Core Data database, so columns move between macOS releases.
/// Require only what the query cannot work without.
pub(super) fn call_schema_supported(conn: &Connection) -> bool {
    if !has_table(conn, "ZCALLRECORD") {
        return false;
    }
    ["Z_PK", "ZDATE", "ZANSWERED", "ZORIGINATED"]
        .iter()
        .all(|column| has_column(conn, "ZCALLRECORD", column))
}

pub(super) fn count_calls(conn: &Connection) -> Result<u64, CallHistoryError> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM ZCALLRECORD", [], |row| row.get(0))?;
    Ok(count.max(0) as u64)
}

pub(super) fn call_bounds(
    conn: &Connection,
) -> Result<(Option<String>, Option<String>), CallHistoryError> {
    let (oldest, newest): (Option<f64>, Option<f64>) = conn.query_row(
        "SELECT MIN(ZDATE), MAX(ZDATE) FROM ZCALLRECORD",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((
        oldest.and_then(core_data_seconds_rfc3339),
        newest.and_then(core_data_seconds_rfc3339),
    ))
}

struct OptionalColumns {
    address: bool,
    name: bool,
    call_type: bool,
    handle_type: bool,
    service_provider: bool,
    device_name: bool,
    unique_id: bool,
    emergency: bool,
    read: bool,
}

impl OptionalColumns {
    fn detect(conn: &Connection) -> Self {
        let present = |column: &str| has_column(conn, "ZCALLRECORD", column);
        Self {
            address: present("ZADDRESS"),
            name: present("ZNAME"),
            call_type: present("ZCALLTYPE"),
            handle_type: present("ZHANDLE_TYPE"),
            service_provider: present("ZSERVICE_PROVIDER"),
            device_name: present("ZORIGINATINGDEVICENAME"),
            unique_id: present("ZUNIQUE_ID"),
            emergency: present("ZWASEMERGENCYCALL"),
            read: present("ZREAD"),
        }
    }

    fn text(&self, present: bool, column: &str) -> String {
        if present {
            format!("NULLIF({column}, '')")
        } else {
            "NULL".to_string()
        }
    }

    fn integer(&self, present: bool, column: &str) -> String {
        if present {
            column.to_string()
        } else {
            "NULL".to_string()
        }
    }
}

pub(super) fn query_calls(
    conn: &Connection,
    query: &CallQuery,
) -> Result<Vec<CallRecord>, CallHistoryError> {
    let columns = OptionalColumns::detect(conn);
    let mut sql = format!(
        r#"SELECT Z_PK, ZDATE, COALESCE(ZDURATION, 0), COALESCE(ZANSWERED, 0), COALESCE(ZORIGINATED, 0),
                  {}, {}, {}, {}, {}, {}, {},
                  COALESCE({}, 0), COALESCE({}, 0)
           FROM ZCALLRECORD
           WHERE ZDATE IS NOT NULL"#,
        columns.text(columns.address, "ZADDRESS"),
        columns.text(columns.name, "ZNAME"),
        columns.integer(columns.call_type, "ZCALLTYPE"),
        columns.integer(columns.handle_type, "ZHANDLE_TYPE"),
        columns.text(columns.service_provider, "ZSERVICE_PROVIDER"),
        columns.text(columns.device_name, "ZORIGINATINGDEVICENAME"),
        columns.text(columns.unique_id, "ZUNIQUE_ID"),
        columns.integer(columns.emergency, "ZWASEMERGENCYCALL"),
        columns.integer(columns.read, "ZREAD"),
    );
    let mut values = Vec::<SqlValue>::new();

    if let Some(since) = query.since {
        sql.push_str(" AND ZDATE >= ?");
        values.push(sql_value(since));
    }
    if let Some(until) = query.until {
        sql.push_str(" AND ZDATE < ?");
        values.push(sql_value(until));
    }
    if let Some(direction) = query.direction {
        sql.push_str(" AND ");
        sql.push_str(direction.sql_predicate());
    }
    if let Some(term) = normalized(query.search.as_deref()) {
        let needle = format!("%{}%", term.to_lowercase());
        sql.push_str(
            " AND (LOWER(COALESCE(ZADDRESS, '')) LIKE ? OR LOWER(COALESCE(ZNAME, '')) LIKE ? OR LOWER(COALESCE(ZSERVICE_PROVIDER, '')) LIKE ?)",
        );
        values.push(SqlValue::Text(needle.clone()));
        values.push(SqlValue::Text(needle.clone()));
        values.push(SqlValue::Text(needle));
    }
    if let Some(handle) = normalized(query.handle.as_deref()) {
        let digits: String = handle.chars().filter(char::is_ascii_digit).collect();
        sql.push_str(" AND (LOWER(COALESCE(ZADDRESS, '')) = LOWER(?)");
        values.push(SqlValue::Text(handle.to_string()));
        if digits.len() >= 7 {
            sql.push_str(
                " OR REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(COALESCE(ZADDRESS, ''), '+', ''), '-', ''), '(', ''), ')', ''), ' ', '') LIKE ?",
            );
            values.push(SqlValue::Text(format!("%{digits}")));
        }
        sql.push(')');
    }
    sql.push_str(" ORDER BY ZDATE DESC, Z_PK DESC LIMIT ? OFFSET ?");
    values.push(SqlValue::Integer(bounded_limit(query.limit) as i64));
    values.push(SqlValue::Integer(query.offset as i64));

    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut calls = Vec::new();
    while let Some(row) = rows.next()? {
        let raw_date: f64 = row.get(1)?;
        let answered = row.get::<_, i64>(3)? != 0;
        let originated = row.get::<_, i64>(4)? != 0;
        let duration: f64 = row.get(2)?;
        let row_id: i64 = row.get(0)?;
        let unique_id: Option<String> = row.get(11)?;
        let service_provider: Option<String> = row.get(9)?;
        calls.push(CallRecord {
            row_id,
            call_id: unique_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| format!("call-{row_id}")),
            started_at: core_data_seconds_rfc3339(raw_date),
            started_at_unix_ms: core_data_seconds_to_datetime(raw_date)
                .map(|date| date.timestamp_millis()),
            duration_seconds: (duration.max(0.0) * 1000.0).round() / 1000.0,
            direction: CallDirection::of(originated, answered),
            answered,
            originated,
            address: row.get(5)?,
            name: row.get(6)?,
            contact_name: None,
            service: CallService::from_provider(service_provider.as_deref()),
            service_provider,
            remote_participants: Vec::new(),
            call_type: row.get(7)?,
            handle_type: row.get(8)?,
            originating_device_name: row.get(10)?,
            was_emergency: row.get::<_, i64>(12)? != 0,
            read: row.get::<_, i64>(13)? != 0,
        });
    }
    drop(rows);
    drop(statement);

    let ids = calls.iter().map(|call| call.row_id).collect::<Vec<_>>();
    let mut participants = participants_by_call(conn, &ids)?;
    for call in &mut calls {
        call.remote_participants = participants.remove(&call.row_id).unwrap_or_default();
    }
    Ok(calls)
}

pub(super) fn participants_by_call(
    conn: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<String>>, CallHistoryError> {
    let mut map = HashMap::new();
    if ids.is_empty()
        || !has_table(conn, "Z_2REMOTEPARTICIPANTHANDLES")
        || !has_table(conn, "ZHANDLE")
    {
        return Ok(map);
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT j.Z_2REMOTEPARTICIPANTCALLS, COALESCE(NULLIF(h.ZVALUE, ''), h.ZNORMALIZEDVALUE)
         FROM Z_2REMOTEPARTICIPANTHANDLES j
         JOIN ZHANDLE h ON h.Z_PK = j.Z_4REMOTEPARTICIPANTHANDLES
         WHERE j.Z_2REMOTEPARTICIPANTCALLS IN ({placeholders})"
    );
    let values = ids
        .iter()
        .map(|id| SqlValue::Integer(*id))
        .collect::<Vec<_>>();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    while let Some(row) = rows.next()? {
        let call_id: i64 = row.get(0)?;
        let handle: Option<String> = row.get(1)?;
        if let Some(handle) = handle.filter(|value| !value.trim().is_empty()) {
            map.entry(call_id).or_insert_with(Vec::new).push(handle);
        }
    }
    Ok(map)
}

fn has_table(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .unwrap_or(false)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut statement) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let found = rows
        .flatten()
        .any(|name| name.eq_ignore_ascii_case(column));
    found
}

fn normalized(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}
