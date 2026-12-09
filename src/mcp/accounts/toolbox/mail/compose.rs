use super::proxy_ing::{
    get_proxy_ing_message_payload, has_explicit_mail_selector, matches_proxy_ing_filter,
    resolve_proxy_ing_account, targets_only_proxy_ing,
};
use crate::mcp::accounts::mail_host::{
    strip_reply_prefixes, ComposeIntent, MailHost, OutboundMailRequest, StagedOutboundMailMove,
};
use crate::ToolCallResultExt as _;
use proxy_node_server::mcp_protocol::{ToolCallResult, ToolCaller};
use serde_json::{json, Value};
use std::sync::Arc;

fn header(value: &str) -> Result<&str, String> {
    if value.chars().any(char::is_control) {
        return Err("Mail headers cannot contain control characters".into());
    }
    Ok(value)
}

fn addresses(value: &Value) -> Result<Vec<String>, String> {
    let mut output = Vec::new();
    let items = match value {
        Value::Null => return Ok(output),
        Value::Array(items) => items.as_slice(),
        _ => std::slice::from_ref(value),
    };
    for item in items {
        let raw = item
            .as_str()
            .or_else(|| item["address"].as_str())
            .ok_or("Invalid mail recipient")?;
        if header(raw)?.trim().is_empty() {
            continue;
        }
        for address in mailparse::addrparse(raw)
            .map_err(|error| error.to_string())?
            .iter()
        {
            let mailparse::MailAddr::Single(single) = address else {
                return Err("Use individual recipient addresses".into());
            };
            if !email_address::EmailAddress::is_valid(&single.addr) {
                return Err("Invalid mail recipient address".into());
            }
            if !output
                .iter()
                .any(|other: &String| other.eq_ignore_ascii_case(&single.addr))
            {
                output.push(single.addr.clone());
            }
        }
    }
    Ok(output)
}

fn internal(recipients: &[String], cc: &[String], bcc: &[String]) -> bool {
    !recipients.is_empty()
        && recipients.iter().chain(cc).chain(bcc).all(|address| {
            address
                .rsplit_once('@')
                .is_some_and(|(_, domain)| domain.eq_ignore_ascii_case("proxy.ing"))
        })
}

async fn bridge(command: &str, args: &Value) -> Result<Value, String> {
    crate::bridge::call_swift_async(command, args)
        .await
        .map_err(|error| error.to_string())
}

async fn external_parent(id: &str, args: &Value) -> Result<(String, Value), String> {
    let mut lookup = json!({"id": id, "reply_parent": true});
    for key in ["account", "provider", "mailbox"] {
        if let Some(value) = args[key].as_str() {
            lookup[key] = json!(value);
        }
    }
    let fetched = bridge("mail.get_message", &lookup).await?;
    let mut matches = Vec::new();
    for group in fetched["results"].as_array().into_iter().flatten() {
        let provider = group["provider"].as_str().ok_or("Missing mail provider")?;
        let result = &group["result"];
        for entry in result["results"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(result))
        {
            if entry["message"].is_object() {
                matches.push((provider.to_owned(), entry["message"].clone()));
            }
        }
    }
    if matches.len() != 1 {
        return Err("Select the account and an existing parent message to reply to".into());
    }
    Ok(matches.pop().unwrap())
}

async fn prepare(
    name: &str,
    args: &Value,
    host: &Option<Arc<dyn MailHost>>,
) -> Result<StagedOutboundMailMove, String> {
    let local = resolve_proxy_ing_account(host);
    let body = args["body"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or("Missing mail body")?;
    let mut to = addresses(&args["to"])?;
    let mut cc = addresses(&args["cc"])?;
    let bcc = addresses(&args["bcc"])?;
    let mut explicit = args.clone();
    if explicit["account"].is_null() {
        explicit["account"] = args["from"].clone();
    }
    let parent_key = ["reply_to_id", "in_reply_to_message_id", "reply_to"]
        .into_iter()
        .find_map(|key| args.get(key))
        .or_else(|| {
            (name == "mail_reply")
                .then(|| args.get("id").or_else(|| args.get("thread_id")))
                .flatten()
        });
    let parent_id = match parent_key {
        Some(value) => Some(
            value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or("Invalid parent message ID")?,
        ),
        None if name == "mail_reply" => return Err("Missing parent message ID".into()),
        None => None,
    };
    let reply_all = match args.get("reply_all") {
        Some(value) => value.as_bool().ok_or("reply_all must be true or false")?,
        None => false,
    };
    if parent_id.is_none()
        && (reply_all
            || ["thread_id", "in_reply_to", "id"]
                .iter()
                .any(|key| !args[key].is_null()))
    {
        return Err("To reply, pass the parent message ID as reply_to_id".into());
    }
    let (mut provider, parent) = if let Some(id) = parent_id {
        let native = matches_proxy_ing_filter(&explicit, &local)
            .then(|| get_proxy_ing_message_payload(host, id, &local))
            .flatten();
        if let Some(message) = native {
            ("proxy.ing".to_owned(), message["message"].clone())
        } else if targets_only_proxy_ing(&explicit, &local) {
            return Err("Parent message not found in the selected mailbox".into());
        } else {
            external_parent(id, &explicit).await?
        }
    } else if targets_only_proxy_ing(&explicit, &local)
        || (!has_explicit_mail_selector(&explicit) && internal(&to, &cc, &bcc))
    {
        ("proxy.ing".into(), Value::Null)
    } else {
        (
            args["provider"].as_str().unwrap_or_default().to_owned(),
            Value::Null,
        )
    };
    let (account, from) = if provider == "proxy.ing" {
        if !matches_proxy_ing_filter(&explicit, &local) {
            return Err("Sender does not match the selected mailbox".into());
        }
        (local.clone(), local.clone())
    } else {
        let mut query = json!({"writable_only":true});
        if !provider.is_empty() {
            query["provider"] = json!(provider);
        }
        let list = bridge("mail.list_accounts", &query).await?;
        let selector = explicit["account"]
            .as_str()
            .or_else(|| parent["account_id"].as_str())
            .or_else(|| parent["account"].as_str());
        let accounts = list["accounts"]
            .as_array()
            .ok_or("Could not read writable mail accounts")?;
        let matches: Vec<_> = accounts
            .iter()
            .filter(|entry| {
                selector.is_none_or(|wanted| {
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
        if matches.is_empty()
            && accounts.is_empty()
            && !has_explicit_mail_selector(&explicit)
            && parent_id.is_none()
            && list["errors"].as_array().is_some_and(Vec::is_empty)
        {
            provider = "proxy.ing".into();
            (local.clone(), local.clone())
        } else {
            let [entry] = matches.as_slice() else {
                return Err("Select one writable sender account".into());
            };
            provider = entry["provider"]
                .as_str()
                .ok_or("Missing mail provider")?
                .into();
            (
                entry["id"].as_str().ok_or("Missing account ID")?.to_owned(),
                entry["email"]
                    .as_str()
                    .filter(|s| email_address::EmailAddress::is_valid(s))
                    .ok_or("Missing sender email address")?
                    .to_owned(),
            )
        }
    };
    if args["from"]
        .as_str()
        .is_some_and(|requested| !from.eq_ignore_ascii_case(requested))
    {
        return Err("From must match the selected sender address".into());
    }
    let field = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            parent.get(key).filter(|v| {
                !v.is_null() && v.as_str() != Some("") && !v.as_array().is_some_and(Vec::is_empty)
            })
        })
    };
    let compose = if let Some(id) = parent_id {
        if to.is_empty() {
            let sender = field(&["sender", "from_address", "from"]);
            let sent_by_self = sender.map(addresses).transpose()?.is_some_and(|senders| {
                senders
                    .iter()
                    .any(|sender| sender.eq_ignore_ascii_case(&from))
            });
            let source = if parent["direction"] == "outbound" || sent_by_self {
                field(&["to_addresses", "to", "recipients"])
            } else {
                field(&["reply_to", "sender", "from_address", "from"])
            };
            to = addresses(source.ok_or("Parent message has no reply recipient")?)?;
            if reply_all {
                to.retain(|address| !address.eq_ignore_ascii_case(&from));
            }
        }
        if reply_all {
            for key in ["to_addresses", "cc_addresses", "to", "cc", "recipients"] {
                for addr in addresses(&parent[key])? {
                    if !addr.eq_ignore_ascii_case(&from)
                        && !to
                            .iter()
                            .chain(&cc)
                            .chain(&bcc)
                            .any(|other| other.eq_ignore_ascii_case(&addr))
                    {
                        cc.push(addr);
                    }
                }
            }
        }
        ComposeIntent::Reply {
            reply_to_id: parent["id"].as_str().unwrap_or(id).to_owned(),
            reply_all,
        }
    } else {
        ComposeIntent::NewThread
    };
    if to.is_empty() {
        return Err("Missing primary mail recipient".into());
    }
    let subject = match args["subject"].as_str() {
        Some(s) if !s.trim().is_empty() => s.to_owned(),
        _ if parent_id.is_some() => format!(
            "Re: {}",
            strip_reply_prefixes(parent["subject"].as_str().unwrap_or("(no subject)"))
        ),
        _ => return Err("Missing mail subject".into()),
    };
    header(&subject)?;
    let content_type = args["content_type"].as_str().unwrap_or("text/plain");
    if !matches!(content_type, "text/plain" | "text/html") {
        return Err("Unsupported mail body format".into());
    }
    let string = |keys: &[&str]| field(keys).and_then(Value::as_str).map(str::to_owned);
    for value in ["internet_message_id", "parent_message_id", "references"]
        .iter()
        .filter_map(|key| parent[key].as_str())
    {
        header(value)?;
    }
    let parent_excerpt = parent_id.map(|id| {
        format!(
            "{} · {}\n{}\n{}\n{}",
            string(&["sender", "from_address"]).unwrap_or_default(),
            string(&["date_received", "created_at"]).unwrap_or_default(),
            parent["subject"].as_str().unwrap_or_default(),
            id,
            string(&["body_preview", "snippet", "body"]).unwrap_or_default()
        )
        .chars()
        .take(2000)
        .collect()
    });
    if provider == "google" && parent_id.is_some() {
        if string(&["internet_message_id"])
            .is_none_or(|id| !id.starts_with('<') || !id.ends_with('>'))
            || string(&["thread_id"]).is_none()
        {
            return Err("The Gmail parent has no message or thread identifier".into());
        }
        if strip_reply_prefixes(&subject)
            != strip_reply_prefixes(parent["subject"].as_str().unwrap_or_default())
        {
            return Err("Keep the Gmail subject unchanged to reply in this thread".into());
        }
    }
    if provider == "local" && content_type == "text/html" {
        return Err("Apple Mail automation requires a plain text body".into());
    }
    Ok(StagedOutboundMailMove {
        provider,
        account,
        from,
        to,
        cc,
        bcc,
        subject,
        body: body.into(),
        content_type: content_type.into(),
        compose,
        thread_id: string(&["thread_id"]),
        in_reply_to: string(&[
            "internet_message_id",
            "provider_message_id",
            "message_id",
            "id",
        ]),
        references: string(&["references", "parent_message_id"]),
        mailbox: string(&["mailbox"]),
        parent_excerpt,
    })
}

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
    let draft = name == "mail_create_draft";
    let requires_person = seat.is_some()
        || agent.is_some()
        || !matches!(
            caller,
            ToolCaller::Owner | ToolCaller::Address { owner_proven: true }
        );
    let result = if !draft
        && requires_person
        && (mail.provider != "proxy.ing" || !internal(&mail.to, &mail.cc, &mail.bcc))
    {
        match host {
            Some(host) => host.stage_outbound_mail_move(mail, agent, seat).await,
            None => Err("Mail approval is unavailable. Nothing was sent.".into()),
        }
    } else {
        deliver(&mail, host, draft).await
    };
    match result {
        Ok(value) => ToolCallResult::structured(value),
        Err(error) => ToolCallResult::error(error),
    }
}

pub async fn deliver(
    mail: &StagedOutboundMailMove,
    host: Option<Arc<dyn MailHost>>,
    draft: bool,
) -> Result<Value, String> {
    if mail.provider == "proxy.ing" {
        let host = host.ok_or("Mail storage unavailable")?;
        if !mail.bcc.is_empty() {
            return Err(
                "The proxy.ing relay cannot deliver blind copies. Select another sender.".into(),
            );
        }
        if !host
            .mailbox()?
            .resolve_local_proxy_ing_email_address()
            .eq_ignore_ascii_case(&mail.from)
        {
            return Err("The approved sender account changed".into());
        }
        let saved = host
            .clone()
            .dispatch(OutboundMailRequest {
                to_addresses: mail.to.clone(),
                cc_addresses: mail.cc.clone(),
                from_name: None,
                subject: mail.subject.clone(),
                body_text: mail.body.clone(),
                body_html: (mail.content_type == "text/html").then(|| mail.body.clone()),
                thread_id: mail.thread_id.clone(),
                in_reply_to: mail.in_reply_to.clone(),
                is_draft: draft,
            })
            .await?;
        if let ComposeIntent::Reply { reply_to_id, .. } = &mail.compose {
            if !draft {
                if let Ok(db) = host.mailbox() {
                    let _ = db.mark_proxy_ing_mail_read(reply_to_id, false);
                }
            }
        }
        return Ok(
            json!({"ok":true,"status":if draft{"draft"}else{"sent"},"provider":mail.provider,"account":mail.from,"thread_id":saved.thread_id,"message":saved}),
        );
    }
    let payload = serde_json::to_value(mail).map_err(|error| error.to_string())?;
    let result = bridge(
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
    Ok(result)
}
