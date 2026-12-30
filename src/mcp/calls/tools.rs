#[allow(unused_imports)]
use crate::error::ToolCallResultExt as _;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use crate::call_history::{
    CallDirection, CallHistoryAccess, CallHistoryStore, CallQuery, DEFAULT_WINDOW_DAYS,
};
use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult};

pub(super) async fn handle_tool_call(
    call: &ToolCallRequest,
    _agent: Option<String>,
    _seat: Option<String>,
) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or_else(|| json!({}));
    match call.name.as_str() {
        "calls_check_access" => match blocking(|store| Ok(store.check_access()?)).await {
            Ok(access) => ToolCallResult::structured(access),
            Err(error) => ToolCallResult::error(error),
        },
        "calls_get_recent" => match call_query(&args) {
            Ok(query) => read_calls(query, None).await,
            Err(error) => ToolCallResult::error(error),
        },
        "calls_search" => {
            let Some(term) = string_arg(&args, "query") else {
                return ToolCallResult::error("query is required");
            };
            match call_query(&args) {
                Ok(query) => read_calls(query, Some(term)).await,
                Err(error) => ToolCallResult::error(error),
            }
        }
        _ => ToolCallResult::error(format!("Unknown calls tool: {}", call.name)),
    }
}

async fn read_calls(query: CallQuery, search: Option<String>) -> ToolCallResult {
    let echoed = query.clone();
    let search_label = search.clone();
    match blocking(move |store| {
        let calls = match search.as_deref() {
            Some(term) => store.search(term, query)?,
            None => store.calls(query)?,
        };
        let store = if calls.is_empty() {
            store_access_block(&store.check_access()?)
        } else {
            json!({ "status": "ok" })
        };
        Ok(json!({
            "store": store,
            "query": {
                "since": echoed.since.map(crate::call_history::format_timestamp),
                "until": echoed.until.map(crate::call_history::format_timestamp),
                "direction": echoed.direction.map(|direction| direction.as_str()),
                "handle": echoed.handle,
                "search": search_label,
                "limit": echoed.limit,
                "offset": echoed.offset,
            },
            "count": calls.len(),
            "calls": calls,
        }))
    })
    .await
    {
        Ok(value) => ToolCallResult::structured(value),
        Err(error) => ToolCallResult::error(error),
    }
}

fn store_access_block(access: &CallHistoryAccess) -> Value {
    json!({
        "status": access.status.as_str(),
        "path": access.path,
        "call_count": access.call_count,
        "newest_call_at": access.newest_call_at,
        "oldest_call_at": access.oldest_call_at,
        "denied": access.denied,
        "error": access.error,
    })
}

/// Run one store operation on the blocking pool and hand back JSON.
async fn blocking<T, F>(operation: F) -> Result<Value, String>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(CallHistoryStore) -> Result<T, crate::call_history::CallHistoryError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let store = CallHistoryStore::default_for_current_user()?;
        operation(store)
    })
    .await
    .map_err(|error| format!("Calls worker failed: {error}"))
    .and_then(|result| result.map_err(|error| error.to_string()))
    .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()))
}

fn call_query(args: &Value) -> Result<CallQuery, String> {
    let since = match string_arg(args, "since") {
        Some(value) => Some(parse_datetime("since", &value)?),
        None => Some(Utc::now() - Duration::days(DEFAULT_WINDOW_DAYS)),
    };
    let until = string_arg(args, "until")
        .map(|value| parse_datetime("until", &value))
        .transpose()?;
    let direction = match string_arg(args, "direction") {
        Some(value) => Some(
            CallDirection::parse(&value)
                .ok_or_else(|| "direction must be incoming, outgoing or missed".to_string())?,
        ),
        None => None,
    };
    Ok(CallQuery {
        since,
        until,
        direction,
        handle: string_arg(args, "handle"),
        search: None,
        limit: usize_arg(args, "limit", 50),
        offset: usize_arg(args, "offset", 0),
    })
}

fn parse_datetime(label: &str, value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|error| format!("{label} must be RFC3339: {error}"))
}

fn string_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn usize_arg(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_window_is_bounded_and_direction_is_validated() {
        let query = call_query(&json!({})).unwrap();
        let since = query.since.expect("default window");
        let expected = Utc::now() - Duration::days(DEFAULT_WINDOW_DAYS);
        assert!((since - expected).num_seconds().abs() < 5);
        assert_eq!(query.limit, 50);

        let missed = call_query(&json!({"direction":"Missed"})).unwrap();
        assert_eq!(missed.direction, Some(CallDirection::Missed));
        assert!(call_query(&json!({"direction":"sideways"})).is_err());
        assert!(call_query(&json!({"since":"2026-12-01"})).is_err());
    }

    #[test]
    fn an_empty_result_carries_the_store_status_so_it_cannot_be_confused_with_denial() {
        let (_dir, store) = crate::call_history::tests::fixture();
        let access = store.check_access().unwrap();
        let block = store_access_block(&access);
        assert_eq!(block["status"], json!("ok"));
        assert_eq!(block["call_count"], json!(8));
        assert_eq!(block["denied"], json!(false));
        assert_eq!(block["error"], json!(null));

        let dir = tempfile::tempdir().unwrap();
        let missing = CallHistoryStore::new(dir.path().join("absent.storedata"));
        let missing_block = store_access_block(&missing.check_access().unwrap());
        assert_eq!(missing_block["status"], json!("missing"));
        assert_eq!(missing_block["call_count"], json!(0));
        assert!(missing_block["error"].as_str().is_some());
        assert_ne!(block["status"], missing_block["status"]);
    }
}
