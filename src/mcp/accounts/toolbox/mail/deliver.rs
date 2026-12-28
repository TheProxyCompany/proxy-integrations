use std::sync::Arc;

use crate::ToolCallResultExt as _;
use serde_json::{json, Value};

use crate::mcp::accounts::mail_host::{
    normalize_recipients_key, staged_mail_sha256, ComposeIntent, MailDispatchMode, MailHost,
    OutboundMailRequest, StagedOutboundMailMove, TrackedProxyMailDraft,
};
use proxy_node_server::mcp_protocol::{ToolCallResult, ToolCaller};

use super::compose::{bridge, prepare};
use super::proxy_ing::{
    matches_proxy_ing_filter, resolve_proxy_ing_account, targets_only_proxy_ing,
};

pub async fn compose(
    name: &str,
    args: &Value,
    host: Option<Arc<dyn MailHost>>,
    caller: ToolCaller,
    agent: Option<String>,
    seat: Option<String>,
) -> ToolCallResult {
    let mail = match prepare(name, args, &host).await {
        Ok(mail) => mail,
        Err(error) => return ToolCallResult::error(error),
    };
    let result = if name == "mail_create_draft" {
        save_draft(&mail, host).await
    } else {
        match host {
            Some(host) => {
                host.stage_outbound_mail_move(mail, caller, agent, seat)
                    .await
            }
            None => Err("Mail approval is unavailable. Nothing was sent.".into()),
        }
    };
    match result {
        Ok(value) => ToolCallResult::structured(value),
        Err(error) => ToolCallResult::error(error),
    }
}

pub async fn update_draft(args: &Value, host: Option<Arc<dyn MailHost>>) -> ToolCallResult {
    let draft_id = match args["draft_id"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(id) => id.to_owned(),
        None => return ToolCallResult::error("Missing draft_id".to_string()),
    };

    let tracked = host
        .as_ref()
        .and_then(|h| h.mailbox().ok())
        .and_then(|db| db.find_tracked_proxy_draft_by_id(&draft_id).ok().flatten());

    let mut merged = args.clone();
    if let Some(tracked_draft) = tracked.as_ref() {
        if let Some(map) = merged.as_object_mut() {
            if map.get("provider").is_none_or(Value::is_null) {
                map.insert("provider".to_string(), json!(tracked_draft.provider));
            }
            if map.get("account").is_none_or(Value::is_null)
                && map.get("from").is_none_or(Value::is_null)
            {
                map.insert("account".to_string(), json!(tracked_draft.account));
            }
            if map.get("reply_to_id").is_none_or(Value::is_null) {
                if let Some(reply_to_id) = tracked_draft.reply_to_id.as_ref() {
                    map.insert("reply_to_id".to_string(), json!(reply_to_id));
                }
            }
        }
    }

    let mail = match prepare("mail_update_draft", &merged, &host).await {
        Ok(mail) => mail,
        Err(error) => return ToolCallResult::error(error),
    };

    match update_draft_by_id(&draft_id, &mail, &host).await {
        Ok(result) => {
            let resulting_draft_id =
                extract_draft_id(&mail.provider, &result).unwrap_or_else(|| draft_id.clone());
            let resulting_thread_id =
                extract_thread_id(&mail.provider, &result).or_else(|| mail.thread_id.clone());
            if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
                if resulting_draft_id != draft_id {
                    let _ = db.remove_tracked_proxy_draft(&mail.provider, &mail.account, &draft_id);
                }
                if tracked.is_some() {
                    let _ = db.record_tracked_proxy_draft(&TrackedProxyMailDraft {
                        provider: mail.provider.clone(),
                        account: mail.account.clone(),
                        draft_id: resulting_draft_id,
                        thread_id: resulting_thread_id,
                        reply_to_id: mail_reply_to_id(&mail),
                        recipients_normalized: normalize_recipients_key(&mail.to, &mail.cc),
                        subject: mail.subject.clone(),
                    });
                }
            }
            ToolCallResult::structured(result)
        }
        Err(error) => ToolCallResult::error(error),
    }
}

pub async fn delete_draft(args: &Value, host: Option<Arc<dyn MailHost>>) -> ToolCallResult {
    let draft_id = match args["draft_id"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(id) => id.to_owned(),
        None => return ToolCallResult::error("Missing draft_id".to_string()),
    };

    let tracked = host
        .as_ref()
        .and_then(|h| h.mailbox().ok())
        .and_then(|db| db.find_tracked_proxy_draft_by_id(&draft_id).ok().flatten());

    let (provider, account) = match resolve_draft_target(args, tracked.as_ref(), &host).await {
        Ok(target) => target,
        Err(error) => return ToolCallResult::error(error),
    };

    match delete_draft_by_id(&provider, &account, &draft_id, &host).await {
        Ok(result) => {
            if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
                let _ = db.remove_tracked_proxy_draft(&provider, &account, &draft_id);
            }
            ToolCallResult::structured(result)
        }
        Err(error) => ToolCallResult::error(error),
    }
}

pub async fn save_draft(
    mail: &StagedOutboundMailMove,
    host: Option<Arc<dyn MailHost>>,
) -> Result<Value, String> {
    let recipients_normalized = normalize_recipients_key(&mail.to, &mail.cc);
    let reply_to_id = mail_reply_to_id(mail);

    let existing = host
        .as_ref()
        .and_then(|h| h.mailbox().ok())
        .and_then(|db| {
            db.find_tracked_proxy_drafts(
                &mail.provider,
                &mail.account,
                mail.thread_id.as_deref(),
                reply_to_id.as_deref(),
                &recipients_normalized,
            )
            .ok()
        })
        .unwrap_or_default();

    let mut updated_in_place = false;
    let mut active_result: Option<Value> = None;
    let mut superseded: Vec<TrackedProxyMailDraft> = Vec::new();

    if let Some((first, rest)) = existing.split_first() {
        if mail.provider != "local" {
            match update_draft_by_id(&first.draft_id, mail, &host).await {
                Ok(result) => {
                    updated_in_place = true;
                    active_result = Some(result);
                    superseded.extend_from_slice(rest);
                }
                Err(_) => {
                    // Fail soft if the previously tracked draft was already manually deleted
                    // by the user or is no longer editable; remove stale row and create fresh.
                    if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
                        let _ = db.remove_tracked_proxy_draft(
                            &first.provider,
                            &first.account,
                            &first.draft_id,
                        );
                    }
                    superseded.extend_from_slice(rest);
                }
            }
        } else {
            superseded.extend_from_slice(&existing);
        }
    }

    let mut result = match active_result {
        Some(value) => value,
        None => dispatch_mail(mail, host.clone(), MailDispatchMode::Draft).await?,
    };

    let new_draft_id = extract_draft_id(&mail.provider, &result);
    let new_thread_id =
        extract_thread_id(&mail.provider, &result).or_else(|| mail.thread_id.clone());

    let mut cleaned_up_draft_ids = Vec::new();
    for old in superseded {
        if new_draft_id.as_deref() == Some(old.draft_id.as_str()) {
            continue;
        }
        if let Ok(delete_receipt) =
            delete_draft_by_id(&old.provider, &old.account, &old.draft_id, &host).await
        {
            let was_deleted = delete_receipt["deleted"].as_bool().unwrap_or(true);
            if was_deleted {
                cleaned_up_draft_ids.push(old.draft_id.clone());
            }
        }
        if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
            let _ = db.remove_tracked_proxy_draft(&old.provider, &old.account, &old.draft_id);
        }
    }

    if let Some(draft_id) = new_draft_id.as_ref() {
        if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
            let _ = db.record_tracked_proxy_draft(&TrackedProxyMailDraft {
                provider: mail.provider.clone(),
                account: mail.account.clone(),
                draft_id: draft_id.clone(),
                thread_id: new_thread_id,
                reply_to_id,
                recipients_normalized,
                subject: mail.subject.clone(),
            });
        }
    }

    if let Some(map) = result.as_object_mut() {
        if updated_in_place {
            map.insert("updated_existing_draft".to_string(), json!(true));
        }
        if !cleaned_up_draft_ids.is_empty() {
            map.insert(
                "cleaned_up_draft_ids".to_string(),
                json!(cleaned_up_draft_ids),
            );
        }
    }

    Ok(result)
}

pub async fn deliver_approved(
    move_id: &str,
    mail: &StagedOutboundMailMove,
    host: Arc<dyn MailHost>,
) -> Result<Value, String> {
    let checksum = staged_mail_sha256(mail)?;
    host.verify_approved_mail_delivery(move_id, &checksum)?;
    dispatch_mail(
        mail,
        Some(host),
        MailDispatchMode::ApprovedMove {
            move_id,
            payload_sha256: &checksum,
        },
    )
    .await
}

pub async fn deliver_direct(
    mail: &StagedOutboundMailMove,
    host: Arc<dyn MailHost>,
) -> Result<Value, String> {
    let receipt = dispatch_mail(mail, Some(host), MailDispatchMode::DirectAutonomy).await?;
    let mut result = json!({
        "ok": true,
        "sent": true,
        "status": "sent",
        "provider": mail.provider,
        "account": mail.from,
        "sent_copy_recorded": receipt.get("sent_copy_recorded").and_then(Value::as_bool),
        "receipt": receipt
    });
    if let Some(error) = receipt.get("sent_copy_error") {
        result["sent_copy_error"] = error.clone();
    }
    if let Some(cleaned) = receipt.get("cleaned_up_draft_ids") {
        result["cleaned_up_draft_ids"] = cleaned.clone();
    }
    Ok(result)
}

async fn dispatch_mail(
    mail: &StagedOutboundMailMove,
    host: Option<Arc<dyn MailHost>>,
    mode: MailDispatchMode<'_>,
) -> Result<Value, String> {
    let draft = matches!(mode, MailDispatchMode::Draft);
    if mail.provider == "proxy.ing" {
        let host_arc = host.clone().ok_or("Mail storage unavailable")?;
        if !mail.bcc.is_empty() {
            return Err(
                "The proxy.ing relay cannot deliver blind copies. Select another sender.".into(),
            );
        }
        if !host_arc
            .mailbox()?
            .resolve_local_proxy_ing_email_address()
            .eq_ignore_ascii_case(&mail.from)
        {
            return Err("The approved sender account changed".into());
        }
        let saved = host_arc
            .clone()
            .dispatch(
                OutboundMailRequest {
                    to_addresses: mail.to.clone(),
                    cc_addresses: mail.cc.clone(),
                    from_name: None,
                    subject: mail.subject.clone(),
                    body_text: mail.body.clone(),
                    body_html: (mail.content_type == "text/html").then(|| mail.body.clone()),
                    reply_to_id: match &mail.compose {
                        ComposeIntent::Reply { reply_to_id, .. } => Some(reply_to_id.clone()),
                        ComposeIntent::NewThread => None,
                    },
                    thread_id: mail.thread_id.clone(),
                    in_reply_to: mail.in_reply_to.clone(),
                    references: mail.references.clone(),
                    is_draft: draft,
                },
                mode,
            )
            .await?;
        if let ComposeIntent::Reply { reply_to_id, .. } = &mail.compose {
            if !draft {
                if let Ok(db) = host_arc.mailbox() {
                    let _ = db.mark_proxy_ing_mail_read(reply_to_id, false);
                }
            }
        }
        let mut result = json!({
            "ok": true,
            "status": if draft { "draft" } else { "sent" },
            "provider": mail.provider,
            "account": mail.from,
            "draft_id": if draft { Some(saved.message.id.clone()) } else { None },
            "thread_id": saved.message.thread_id,
            "sent": !draft,
            "sent_copy_recorded": saved.sent_copy_recorded,
            "message": saved.message
        });
        if let Some(error) = saved.sent_copy_error {
            result["sent_copy_error"] = error.into();
        }
        if !draft {
            let cleaned = cleanup_superseded_proxy_drafts(
                mail,
                Some(saved.message.thread_id.as_str()),
                &host,
            )
            .await;
            if !cleaned.is_empty() {
                result["cleaned_up_draft_ids"] = json!(cleaned);
            }
        }
        return Ok(result);
    }
    let payload = serde_json::to_value(mail).map_err(|error| error.to_string())?;
    let mut result = bridge(
        if draft {
            "mail.create_draft"
        } else {
            "mail.send"
        },
        &payload,
    )
    .await?;
    if !result["results"].as_array().is_some_and(|entries| {
        entries.len() == 1
            && entries[0]["provider"] == mail.provider
            && entries[0]["result"]["succeeded"] == true
    }) {
        return Err("The mail provider did not confirm the operation".into());
    }
    if !draft {
        let receipt_thread_id = extract_thread_id(&mail.provider, &result);
        let cleaned =
            cleanup_superseded_proxy_drafts(mail, receipt_thread_id.as_deref(), &host).await;
        if !cleaned.is_empty() {
            if let Some(map) = result.as_object_mut() {
                map.insert("cleaned_up_draft_ids".to_string(), json!(cleaned));
            }
        }
    }
    Ok(result)
}

async fn cleanup_superseded_proxy_drafts(
    mail: &StagedOutboundMailMove,
    receipt_thread_id: Option<&str>,
    host: &Option<Arc<dyn MailHost>>,
) -> Vec<String> {
    let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) else {
        return Vec::new();
    };
    let recipients_normalized = normalize_recipients_key(&mail.to, &mail.cc);
    let reply_to_id = mail_reply_to_id(mail);
    let thread_id = receipt_thread_id
        .filter(|value| !value.trim().is_empty())
        .or(mail.thread_id.as_deref());

    let matches = match db.find_tracked_proxy_drafts(
        &mail.provider,
        &mail.account,
        thread_id,
        reply_to_id.as_deref(),
        &recipients_normalized,
    ) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    drop(db);

    let mut cleaned = Vec::new();
    for tracked in matches {
        if let Ok(receipt) =
            delete_draft_by_id(&tracked.provider, &tracked.account, &tracked.draft_id, host).await
        {
            if receipt["deleted"].as_bool().unwrap_or(true) {
                cleaned.push(tracked.draft_id.clone());
            }
        }
        // Always remove the tracking row after a send (even if user already manually deleted it).
        if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
            let _ = db.remove_tracked_proxy_draft(
                &tracked.provider,
                &tracked.account,
                &tracked.draft_id,
            );
        }
    }
    cleaned
}

async fn update_draft_by_id(
    draft_id: &str,
    mail: &StagedOutboundMailMove,
    host: &Option<Arc<dyn MailHost>>,
) -> Result<Value, String> {
    if mail.provider == "proxy.ing" {
        let host = host.as_ref().ok_or("Mail storage unavailable")?;
        if !mail.bcc.is_empty() {
            return Err(
                "The proxy.ing relay cannot deliver blind copies. Select another sender.".into(),
            );
        }
        let db = host.mailbox()?;
        let body_html = (mail.content_type == "text/html").then_some(mail.body.as_str());
        let updated = db
            .update_proxy_ing_mail_draft(
                draft_id,
                &mail.to,
                &mail.cc,
                &mail.subject,
                &mail.body,
                body_html,
            )?
            .ok_or_else(|| format!("Draft {draft_id} was not found in proxy.ing Drafts"))?;
        return Ok(json!({
            "ok": true,
            "status": "draft",
            "provider": "proxy.ing",
            "account": mail.from,
            "draft_id": updated.id,
            "thread_id": updated.thread_id,
            "sent": false,
            "message": updated
        }));
    }

    let mut payload = serde_json::to_value(mail).map_err(|error| error.to_string())?;
    if let Some(map) = payload.as_object_mut() {
        map.insert("draft_id".to_string(), json!(draft_id));
    }
    let result = bridge("mail.update_draft", &payload).await?;
    if !result["results"].as_array().is_some_and(|entries| {
        entries.len() == 1
            && entries[0]["provider"] == mail.provider
            && entries[0]["result"]["succeeded"] == true
    }) {
        return Err("The mail provider did not confirm the draft update".into());
    }
    Ok(result)
}

async fn delete_draft_by_id(
    provider: &str,
    account: &str,
    draft_id: &str,
    host: &Option<Arc<dyn MailHost>>,
) -> Result<Value, String> {
    if provider.eq_ignore_ascii_case("proxy.ing") {
        let host = host.as_ref().ok_or("Mail storage unavailable")?;
        let db = host.mailbox()?;
        let deleted = db.delete_proxy_ing_mail_draft(draft_id)?;
        return Ok(json!({
            "ok": true,
            "provider": "proxy.ing",
            "account": account,
            "draft_id": draft_id,
            "deleted": deleted,
            "already_deleted": !deleted
        }));
    }

    let payload = json!({
        "provider": provider,
        "account": account,
        "draft_id": draft_id
    });
    let result = bridge("mail.delete_draft", &payload).await?;
    let entry = result["results"]
        .as_array()
        .and_then(|entries| (entries.len() == 1).then(|| &entries[0]))
        .filter(|entry| entry["provider"] == provider && entry["result"]["succeeded"] == true)
        .ok_or("The mail provider did not confirm the draft deletion")?;
    let deleted = entry["result"]["deleted"].as_bool().unwrap_or(true);
    let already_deleted = entry["result"]["already_deleted"]
        .as_bool()
        .unwrap_or(!deleted);
    Ok(json!({
        "ok": true,
        "provider": provider,
        "account": account,
        "draft_id": draft_id,
        "deleted": deleted,
        "already_deleted": already_deleted,
        "receipt": result
    }))
}

async fn resolve_draft_target(
    args: &Value,
    tracked: Option<&TrackedProxyMailDraft>,
    host: &Option<Arc<dyn MailHost>>,
) -> Result<(String, String), String> {
    let local = resolve_proxy_ing_account(host);
    let explicit_provider = args["provider"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let explicit_account = args["account"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if let Some(tracked) = tracked {
        let provider = explicit_provider
            .unwrap_or(&tracked.provider)
            .to_ascii_lowercase();
        let account = explicit_account.unwrap_or(&tracked.account).to_owned();
        return Ok((provider, account));
    }

    if targets_only_proxy_ing(args, &local) {
        return Ok(("proxy.ing".to_string(), local));
    }

    if explicit_provider.is_none() && explicit_account.is_none() {
        if let Some(draft_id) = args["draft_id"].as_str() {
            if let Some(db) = host.as_ref().and_then(|h| h.mailbox().ok()) {
                if db
                    .get_proxy_ing_mail_message(draft_id)
                    .ok()
                    .flatten()
                    .is_some_and(|msg| msg.mailbox.eq_ignore_ascii_case("drafts"))
                {
                    return Ok(("proxy.ing".to_string(), local));
                }
            }
        }
    }

    let mut query = json!({"writable_only": true});
    if let Some(provider) = explicit_provider {
        query["provider"] = json!(provider);
    }
    let list = bridge("mail.list_accounts", &query).await?;
    let accounts = list["accounts"]
        .as_array()
        .ok_or("Could not read writable mail accounts")?;
    let matches: Vec<_> = accounts
        .iter()
        .filter(|entry| {
            explicit_account.is_none_or(|wanted| {
                [
                    "id",
                    "email",
                    "provider_account_id",
                    "display_name",
                    "operation_selector",
                ]
                .iter()
                .any(|key| {
                    entry[key]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(wanted))
                })
            })
        })
        .collect();
    if matches.is_empty() && matches_proxy_ing_filter(args, &local) {
        return Ok(("proxy.ing".to_string(), local));
    }
    let [entry] = matches.as_slice() else {
        return Err("Select one writable mail account for this draft".into());
    };
    let provider = entry["provider"]
        .as_str()
        .ok_or("Missing mail provider")?
        .to_owned();
    let account = entry["id"].as_str().ok_or("Missing account ID")?.to_owned();
    Ok((provider, account))
}

fn mail_reply_to_id(mail: &StagedOutboundMailMove) -> Option<String> {
    match &mail.compose {
        ComposeIntent::Reply { reply_to_id, .. } => Some(reply_to_id.clone()),
        ComposeIntent::NewThread => None,
    }
}

fn extract_draft_id(provider: &str, result: &Value) -> Option<String> {
    if provider == "proxy.ing" {
        return result["draft_id"]
            .as_str()
            .or_else(|| result["message"]["id"].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    result["results"]
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| {
            entry["result"]["draft_id"]
                .as_str()
                .or_else(|| entry["result"]["draft"]["id"].as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn extract_thread_id(provider: &str, result: &Value) -> Option<String> {
    if provider == "proxy.ing" {
        return result["thread_id"]
            .as_str()
            .or_else(|| result["message"]["thread_id"].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    result["results"]
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| {
            entry["result"]["thread_id"]
                .as_str()
                .or_else(|| entry["result"]["draft"]["message"]["threadId"].as_str())
                .or_else(|| entry["result"]["draft"]["conversation_id"].as_str())
                .or_else(|| entry["result"]["draft"]["thread_id"].as_str())
                .or_else(|| entry["result"]["message"]["thread_id"].as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
