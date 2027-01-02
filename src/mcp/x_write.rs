use proxy_node_server::mcp_protocol::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const OPERATIONS: &[(&str, &str, &str)] = &[
    ("x_post", "post", "Post"),
    ("x_repost", "repost", "Repost"),
    ("x_send_dm", "send_dm", "Send direct message"),
    ("x_bookmark", "bookmark", "Bookmark"),
    ("x_like", "like", "Like"),
    ("x_follow", "follow", "Follow"),
    ("x_unfollow", "unfollow", "Unfollow"),
    ("x_delete", "delete", "Delete post"),
    ("x_block", "block", "Block"),
    ("x_mute", "mute", "Mute"),
];

pub(super) fn operation(tool: &str) -> Option<&'static str> {
    OPERATIONS
        .iter()
        .find(|(name, _, _)| *name == tool)
        .map(|x| x.1)
}

pub fn label(operation: &str) -> Option<&'static str> {
    OPERATIONS
        .iter()
        .find(|(_, op, _)| *op == operation)
        .map(|x| x.2)
}

pub(super) fn definitions() -> impl Iterator<Item = ToolDefinition> {
    OPERATIONS.iter().map(|&(name, operation, label)| {
        let id = json!({"type":"string","pattern":"^[0-9]{1,20}$"});
        let mut properties = json!({"account":{"type":"string","description":"Connected @handle"}});
        let required = match operation {
            "post" => {
                properties["text"] = json!({"type":"string","maxLength":25000});
                properties["reply_to_id"] = id.clone();
                properties["quote_tweet_id"] = id.clone();
                properties["media_ids"] = json!({"type":"array","items":id,"minItems":1,"maxItems":4});
                vec!["text"]
            }
            "send_dm" => {
                properties["text"] = json!({"type":"string","maxLength":10000});
                properties["participant_id"] = id;
                vec!["participant_id","text"]
            }
            "repost" | "bookmark" | "like" | "delete" => {
                properties["post_id"] = id;
                vec!["post_id"]
            }
            _ => {
                properties["target_user_id"] = id;
                vec!["target_user_id"]
            }
        };
        ToolDefinition {
            name: name.into(), title: None, description: format!("Prepare a {label} Move for the account holder to approve."),
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            output_schema: None, annotations: json!({"readOnlyHint":false,"destructiveHint":matches!(operation,"delete"|"block")}),
        }
    })
}

// Field order is part of the X gateway's signed JSON representation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_tweet_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_user_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Write {
    pub account_id: String,
    pub handle: String,
    pub x_user_id: String,
    pub operation: String,
    pub payload: Payload,
}

impl Write {
    pub fn terms(&self) -> Result<(&'static str, &'static str, &'static str), String> {
        let value = serde_json::to_value(&self.payload).map_err(|e| e.to_string())?;
        let fields = value.as_object().unwrap();
        let op = self.operation.as_str();
        let allowed: &[&str] = match op {
            "post" => &["text", "reply_to_id", "quote_tweet_id", "media_ids"],
            "send_dm" => &["participant_id", "text"],
            "repost" | "bookmark" | "like" | "delete" => &["post_id"],
            "follow" | "unfollow" | "block" | "mute" => &["target_user_id"],
            _ => return Err("Unknown X action".into()),
        };
        if !fields.contains_key(allowed[0])
            || fields.keys().any(|key| !allowed.contains(&key.as_str()))
        {
            return Err("Invalid fields for this X action".into());
        }
        let valid_id = |id: &Value| {
            id.as_str().is_some_and(|s| {
                !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
            })
        };
        for (key, val) in fields {
            if key == "text" {
                continue;
            }
            let valid = if key == "media_ids" {
                val.as_array()
                    .is_some_and(|ids| (1..=4).contains(&ids.len()) && ids.iter().all(valid_id))
            } else {
                valid_id(val)
            };
            if !valid {
                return Err(format!("Invalid {key}"));
            }
        }
        let text = self.payload.text.as_deref().unwrap_or_default();
        if matches!(op, "post" | "send_dm")
            && (text.trim().is_empty()
                || text.encode_utf16().count() > if op == "post" { 25000 } else { 10000 })
        {
            return Err("Invalid X message text".into());
        }
        let has_url = |text: &str| {
            let lower = text.to_ascii_lowercase();
            ["http://", "https://"].iter().any(|prefix| {
                lower.match_indices(prefix).any(|(i, _)| {
                    lower[i + prefix.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| !c.is_whitespace() && c != '\u{feff}')
                })
            })
        };
        Ok(match op {
            "post" if has_url(text) => ("tweet.write", "post.create_with_url", "$0.23000"),
            "post" => ("tweet.write", "post.create", "$0.01725"),
            "send_dm" => ("dm.write", "dm.create", "$0.01725"),
            "bookmark" => ("bookmark.write", "bookmark.write", "$0.00575"),
            "delete" => ("tweet.write", "interaction.delete", "$0.01150"),
            "unfollow" => ("follows.write", "interaction.delete", "$0.01150"),
            "repost" => ("tweet.write", "interaction.create", "$0.01725"),
            "like" => ("like.write", "interaction.create", "$0.01725"),
            "follow" => ("follows.write", "interaction.create", "$0.01725"),
            "block" => ("block.write", "interaction.create", "$0.01725"),
            "mute" => ("mute.write", "interaction.create", "$0.01725"),
            _ => unreachable!(),
        })
    }

    pub fn digest(&self) -> Result<String, String> {
        #[derive(Serialize)]
        struct Canonical<'a> {
            x_user_id: &'a str,
            operation: &'a str,
            sku: &'a str,
            payload: &'a Payload,
        }
        let (_, sku, _) = self.terms()?;
        let bytes = serde_json::to_vec(&Canonical {
            x_user_id: &self.x_user_id,
            operation: &self.operation,
            sku,
            payload: &self.payload,
        })
        .map_err(|e| e.to_string())?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }
}
