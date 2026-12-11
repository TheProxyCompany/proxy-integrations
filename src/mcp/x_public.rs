use reqwest::{redirect::Policy, Client};
use serde_json::{json, Value};
use std::time::Duration;

async fn public_json(http: &Client, url: &str, query: &[(&str, &str)]) -> Option<Value> {
    let mut response = http
        .get(url)
        .query(query)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > 256 * 1024 - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

pub async fn public_post(id: &str) -> Option<Value> {
    if id.is_empty() || id.len() > 20 || !id.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let http = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let source = format!("https://x.com/i/status/{id}");
    if let Some(post) = public_json(
        &http,
        "https://cdn.syndication.twimg.com/tweet-result",
        &[("id", id), ("lang", "en"), ("token", "1")],
    )
    .await
    .filter(|post| post["id_str"].as_str() == Some(id))
    .and_then(|post| syndication_post(id, &post))
    {
        return Some(post);
    }
    let embed = public_json(
        &http,
        "https://publish.twitter.com/oembed",
        &[
            ("url", &source),
            ("omit_script", "true"),
            ("hide_thread", "true"),
        ],
    )
    .await?;
    embed_post(id, &embed)
}

fn syndication_post(id: &str, post: &Value) -> Option<Value> {
    let text = post["text"].as_str()?;
    if text.is_empty()
        || post["truncated"] == true
        || !post["note_tweet"].is_null()
        || text.contains("… https://t.co/")
    {
        return None;
    }
    Some(
        json!({"data":{"id":id,"text":text,"author_handle":post["user"]["screen_name"],"author_name":post["user"]["name"],"created_at":post["created_at"]},
        "url":format!("https://x.com/i/status/{id}"),"source":"syndication"}),
    )
}

fn embed_post(id: &str, embed: &Value) -> Option<Value> {
    let source = format!("https://x.com/i/status/{id}");
    let html = embed["html"].as_str()?;
    if html.is_empty()
        || html.contains("… https://t.co/")
        || html.contains("&hellip; https://t.co/")
    {
        return None;
    }
    let paragraph = html
        .split_once("<p")?
        .1
        .split_once('>')?
        .1
        .split_once("</p>")?
        .0;
    let plain = html2text::config::plain_no_decorate()
        .string_from_read(paragraph.as_bytes(), 100000)
        .ok()?;
    let text = plain.trim_end();
    if text.is_empty() || text.contains("… https://t.co/") {
        return None;
    }
    let author = reqwest::Url::parse(embed["author_url"].as_str()?).ok()?;
    Some(
        json!({"data":{"id":id,"text":text,"author_handle":author.path().trim_matches('/'),"author_name":embed["author_name"],"created_at":null},
        "url":source,"source":"oembed","embed_html":html}),
    )
}

pub(super) fn api_post(id: &str, value: &Value) -> Option<Value> {
    let data = &value["data"];
    if data["id"].as_str()? != id {
        return None;
    }
    let text = [&data["note_tweet"]["text"], &data["text"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|text| !text.trim().is_empty())?;
    let author = value["includes"]["users"]
        .as_array()
        .and_then(|users| users.iter().find(|u| u["id"] == data["author_id"]));
    let mut post = json!({"data":{"id":id,"text":text,"author_handle":author.map(|u| &u["username"]),
        "author_name":author.map(|u| &u["name"]), "created_at":data["created_at"]},
        "url":format!("https://x.com/i/status/{id}"),"source":"api"});
    if let Some(includes) = value.get("includes") {
        post["includes"] = includes.clone();
    }
    Some(post)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_metered_post_responses_keep_text_and_author_fields() {
        for text in [
            "More soon...",
            "More soon…",
            "More soon… https://t.co/example",
        ] {
            let syndicated = syndication_post(
                "1",
                &json!({"text":text, "user":{"screen_name":"jAppleseed","name":"Steve"}}),
            );
            let embedded = embed_post(
                "1",
                &json!({"html":format!("<blockquote><p>{text}</p></blockquote>"), "author_name":"Steve", "author_url":"https://x.com/jAppleseed"}),
            );
            if text.ends_with("/example") {
                assert!(syndicated.is_none() && embedded.is_none());
                continue;
            }
            let api = api_post("1", &json!({"data":{"id":"1","text":"short","note_tweet":{"text":text},"author_id":"2"}, "includes":{"users":[{"id":"2","username":"jAppleseed","name":"Steve"}]}})).unwrap();
            for (name, post) in [
                ("syndication", syndicated.unwrap()),
                ("oembed", embedded.unwrap()),
                ("api", api),
            ] {
                assert_eq!(
                    post["data"],
                    json!({"id":"1","text":text,"author_handle":"jAppleseed","author_name":"Steve","created_at":null})
                );
                assert_eq!(post["url"], "https://x.com/i/status/1");
                assert_eq!(post["source"], name);
            }
        }
    }
}
