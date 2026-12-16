use std::sync::Arc;

use crate::ToolCallResultExt as _;
use serde_json::{json, Value};

use crate::mcp::accounts::mail_host::{
    staged_mail_sha256, ComposeIntent, MailDispatchMode, MailHost, OutboundMailRequest,
    StagedOutboundMailMove,
};
use proxy_node_server::mcp_protocol::{ToolCallResult, ToolCaller};

use super::compose::{bridge, prepare};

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

pub async fn save_draft(
    mail: &StagedOutboundMailMove,
    host: Option<Arc<dyn MailHost>>,
) -> Result<Value, String> {
    dispatch_mail(mail, host, MailDispatchMode::Draft).await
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
    Ok(result)
}

async fn dispatch_mail(
    mail: &StagedOutboundMailMove,
    host: Option<Arc<dyn MailHost>>,
    mode: MailDispatchMode<'_>,
) -> Result<Value, String> {
    let draft = matches!(mode, MailDispatchMode::Draft);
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
                if let Ok(db) = host.mailbox() {
                    let _ = db.mark_proxy_ing_mail_read(reply_to_id, false);
                }
            }
        }
        let mut result = json!({
            "ok": true,
            "status": if draft { "draft" } else { "sent" },
            "provider": mail.provider,
            "account": mail.from,
            "thread_id": saved.message.thread_id,
            "sent": !draft,
            "sent_copy_recorded": saved.sent_copy_recorded,
            "message": saved.message
        });
        if let Some(error) = saved.sent_copy_error {
            result["sent_copy_error"] = error.into();
        }
        return Ok(result);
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
