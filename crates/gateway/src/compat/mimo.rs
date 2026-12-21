use mahoquot_providers::MIMO_SYSTEM_MARKER;

/// Prepend the anti-abuse marker unless a system message already carries it.
/// Without it the free endpoint answers 403 "Illegal access".
pub fn inject_system_marker(body: &mut serde_json::Value) {
    let Some(messages) = body.get("messages").and_then(serde_json::Value::as_array) else {
        return;
    };
    let present = messages.iter().any(|message| {
        is_marker_system_message(
            message.get("role").and_then(serde_json::Value::as_str),
            message.get("content").and_then(serde_json::Value::as_str),
            MIMO_SYSTEM_MARKER,
        )
    });
    if present {
        return;
    }
    let mut marked = vec![serde_json::json!({
        "role": "system",
        "content": MIMO_SYSTEM_MARKER,
    })];
    marked.extend(messages.iter().cloned());
    body["messages"] = serde_json::Value::Array(marked);
}

pub fn session_affinity_id() -> &'static str {
    use std::sync::OnceLock;
    static SESSION: OnceLock<String> = OnceLock::new();
    SESSION.get_or_init(|| {
        use rand::Rng;
        let suffix: String = rand::thread_rng()
            .sample_iter(rand::distributions::Alphanumeric)
            .take(24)
            .map(char::from)
            .collect();
        format!("ses_{}", suffix.to_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_is_prepended_once_and_never_duplicated() {
        let mut body = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
        inject_system_marker(&mut body);
        inject_system_marker(&mut body);
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], MIMO_SYSTEM_MARKER);
        assert_eq!(messages[1]["content"], "hi");
    }

    #[test]
    fn an_existing_system_message_carrying_the_marker_is_left_alone() {
        let mut body = serde_json::json!({
            "messages": [{"role": "system", "content": format!("{MIMO_SYSTEM_MARKER} Extra rules.")}]
        });
        inject_system_marker(&mut body);
        assert_eq!(body["messages"].as_array().expect("messages").len(), 1);
    }

    #[test]
    fn a_body_without_messages_is_untouched() {
        let mut body = serde_json::json!({"input": "responses-shaped"});
        inject_system_marker(&mut body);
        assert_eq!(body, serde_json::json!({"input": "responses-shaped"}));
    }

    #[test]
    fn the_session_affinity_id_is_stable_for_the_process() {
        assert_eq!(session_affinity_id(), session_affinity_id());
        assert!(session_affinity_id().starts_with("ses_"));
    }
}

fn is_marker_system_message(role: Option<&str>, content: Option<&str>, marker: &str) -> bool {
    role == Some("system")
        && content.is_some_and(|c| {
            let m = marker.as_bytes();
            m.is_empty() || c.as_bytes().windows(m.len()).any(|w| w == m)
        })
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_is_marker_system_message_invariants() {
        let roles = [None, Some("system"), Some("user"), Some("")];
        let contents = [None, Some("mk"), Some("xmk"), Some("abc"), Some("")];
        let ridx: usize = kani::any();
        let cidx: usize = kani::any();
        kani::assume(ridx < roles.len() && cidx < contents.len());
        let role = roles[ridx];
        let content = contents[cidx];
        let matched = is_marker_system_message(role, content, "mk");
        if role != Some("system") || content.is_none() {
            assert!(!matched);
        }
        if role == Some("system") && (content == Some("mk") || content == Some("xmk")) {
            assert!(matched);
        }
        if content == Some("abc") || content == Some("") {
            assert!(!matched);
        }
    }
}
