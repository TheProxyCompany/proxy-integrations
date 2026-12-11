use proxy_integrations::mcp::x_write::Write;
use serde_json::json;

#[test]
fn approved_writes_match_the_gateway_wire_contract() {
    for (operation, payload, expected) in [
        (
            "post",
            json!({"text":"hello"}),
            "e3768a64ba916b95cb9edaa7fbd7db57d6a5403b62e45ee3c714c3b580997627",
        ),
        (
            "post",
            json!({"text":"ship https://proxy.ing"}),
            "0886c66923db623119bacf6a0b2bb0bec7279898fc68550a6f7d64ea7aa9d3f8",
        ),
        (
            "post",
            json!({"text":"Café 🛰️\nready","reply_to_id":"12","quote_tweet_id":"34","media_ids":["56","78"]}),
            "60553fd61bc5bad836240fec3cb0dc0f966e9dcf3f02171c23bc6c048fac650b",
        ),
        (
            "repost",
            json!({"post_id":"7"}),
            "bcefbbbc1e764793be343278219153a2a961c9025914fbbd17fd6dfab207e291",
        ),
        (
            "send_dm",
            json!({"participant_id":"5","text":"Hi, Steve"}),
            "e155bb32c6ca7b6dc7c55d324e6d6ff0f315ff6f955f5ac4dbab7a8368cc7285",
        ),
        (
            "bookmark",
            json!({"post_id":"7"}),
            "498d58a4fd77a18136f63e7b31add733372cbfd3d2cb9311df23ed6531a1e4ff",
        ),
        (
            "like",
            json!({"post_id":"7"}),
            "7e82a4b776cf89215c0999e1b87f090a3a8f38643845a32c2564c78ad2725f95",
        ),
        (
            "follow",
            json!({"target_user_id":"23"}),
            "abab4c58fec7dc6b932e303f11c1ea0414dbba18003fff9723ebc87f02f77429",
        ),
        (
            "unfollow",
            json!({"target_user_id":"23"}),
            "5e178ff6253f727db6862221d19c6fba8c005c6d2642fbf54280217ff3be1a9b",
        ),
        (
            "delete",
            json!({"post_id":"7"}),
            "72753440616809ab04a07ba86a4d6c1384107cd37d914fd3e1a9c7bc97feae63",
        ),
        (
            "block",
            json!({"target_user_id":"23"}),
            "2cf5456ae23ae5dfecf1dbc3b7495c3acd1327f1e8a1c4eca25da2c2976d2221",
        ),
        (
            "mute",
            json!({"target_user_id":"23"}),
            "fcd708da5003240c72977eee87d96f316b42efec9e68ed7e783ec0379541c742",
        ),
    ] {
        let write = Write {
            account_id: "local".into(),
            x_user_id: "123".into(),
            handle: "@jAppleseed".into(),
            operation: operation.into(),
            payload: serde_json::from_value(payload).unwrap(),
        };
        assert_eq!(write.digest().unwrap(), expected, "{operation}");
    }
}
