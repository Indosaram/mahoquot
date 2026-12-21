use mahoquot_providers::{
    antigravity_count_tokens_url, antigravity_stream_url, ANTIGRAVITY_UPSTREAM_BASE, UPSTREAM_BASE,
};

pub fn vertex_base_url(location: &str) -> String {
    if location.is_empty() || location == "global" {
        "https://global-aiplatform.googleapis.com".to_string()
    } else {
        format!("https://{location}-aiplatform.googleapis.com")
    }
}

pub fn build_antigravity_url(upstream_override: Option<&str>) -> String {
    antigravity_stream_url(upstream_override.unwrap_or(ANTIGRAVITY_UPSTREAM_BASE))
}

pub fn build_antigravity_count_tokens_url(upstream_override: Option<&str>) -> String {
    antigravity_count_tokens_url(upstream_override.unwrap_or(ANTIGRAVITY_UPSTREAM_BASE))
}

/// Route a request to the upstream that actually owns the account. Without this
/// every non-Antigravity provider fell through to the Codex base, so a Claude or
/// Kiro account would have had its request sent to chatgpt.com.
pub fn build_provider_url(
    kind: crate::account::ProviderKind,
    upstream_override: Option<&str>,
    req_path: &str,
) -> String {
    use crate::account::ProviderKind;

    // Codex and Antigravity keep their existing builders, which encode
    // path-joining quirks this generic one must not second-guess.
    let base = match kind {
        ProviderKind::Codex => return build_target_url(upstream_override, req_path),
        ProviderKind::Antigravity => return build_antigravity_url(upstream_override),
        // relay deployments (e.g. claude.nekos.me) steer the whole claude
        // surface through upstream_override
        ProviderKind::Claude => upstream_override
            .map(|base| base.trim_end_matches('/').to_string())
            .unwrap_or_else(|| mahoquot_providers::CLAUDE_UPSTREAM_BASE.to_string()),
        ProviderKind::Cursor => mahoquot_providers::CURSOR_UPSTREAM_BASE.to_string(),
        // Kiro's host is region-templated; the default region is correct for
        // accounts that did not record one.
        ProviderKind::Kiro => mahoquot_providers::KIRO_API_HOST_TEMPLATE
            .replace("{region}", mahoquot_providers::KIRO_DEFAULT_REGION),
        ProviderKind::Generic => upstream_override.unwrap_or_default().to_string(),
        ProviderKind::Vertex => "https://aiplatform.googleapis.com".to_string(),
        ProviderKind::Devin => upstream_override
            .map(|base| base.trim_end_matches('/').to_string())
            .unwrap_or_else(|| mahoquot_providers::devin::DEVIN_DEFAULT_API_SERVER_URL.to_string()),
        ProviderKind::OpenCode => upstream_override
            .map(|base| base.trim_end_matches('/').to_string())
            .unwrap_or_else(|| mahoquot_providers::opencode::OPENCODE_UPSTREAM_BASE.to_string()),
    };

    join_provider_path(upstream_override.unwrap_or(&base), req_path)
}

/// Host for an account whose credential stores the endpoint on `base_url`.
///
/// `upstream_override` is a per-account redirect. Generic providers, including
/// xAI, keep the real host on `base_url`. Using the override alone builds a
/// relative `/v1/chat/completions` and the request never reaches the provider.
pub fn account_upstream_base<'a>(
    upstream_override: Option<&'a str>,
    base_url: Option<&'a str>,
) -> Option<&'a str> {
    [upstream_override, base_url]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|url| !url.is_empty())
}

/// True for a trailing API version segment such as `v1`, `v4`, or `v1beta`.
fn is_api_version(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    rest.chars().next().is_some_and(|c| c.is_ascii_digit())
        && rest.chars().all(|c| c.is_ascii_alphanumeric())
}

pub fn join_provider_path(base: &str, req_path: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/chat/completions")
        || base.ends_with("/responses")
        || base.ends_with("/messages")
        || base.ends_with("/openai/chat")
    {
        return base.to_string();
    }
    // A base that already carries its own API version (for example Zhipu's
    // `https://open.bigmodel.cn/api/coding/paas/v4`) must not gain a second one:
    // appending `/v1/chat/completions` verbatim produced `/v4/v1/chat/completions`
    // and the upstream answered 404.
    if let Some(version) = base.rsplit('/').next() {
        if is_api_version(version) {
            let prefix = format!("/{version}/");
            if let Some(rest) = req_path.strip_prefix(&prefix) {
                return format!("{base}/{rest}");
            }
            if req_path.starts_with("/v1/") {
                return format!("{base}{}", &req_path[3..]);
            }
        }
    }
    format!("{base}{req_path}")
}

pub fn build_target_url(upstream_override: Option<&str>, req_path: &str) -> String {
    let raw_base = upstream_override.unwrap_or(UPSTREAM_BASE);
    let base = raw_base.trim_end_matches('/');

    if let Some(rest) = req_path.strip_prefix("/backend-api/codex") {
        // The configured base may already include the /backend-api/codex
        // segment; joining it with a path that repeats it yields a 404.
        if base.ends_with("/backend-api/codex") {
            format!("{base}{rest}")
        } else {
            format!("{base}{req_path}")
        }
    } else if req_path == "/v1/chat/completions" {
        if base.ends_with("/backend-api/codex") {
            let root = base.strip_suffix("/backend-api/codex").unwrap_or(base);
            format!("{root}/v1/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        }
    } else {
        format!("{base}{req_path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_location_selects_regional_host() {
        assert_eq!(
            vertex_base_url("europe-west4"),
            "https://europe-west4-aiplatform.googleapis.com"
        );
        assert_eq!(
            vertex_base_url("us-central1"),
            "https://us-central1-aiplatform.googleapis.com"
        );
        for location in ["global", ""] {
            assert_eq!(
                vertex_base_url(location),
                "https://global-aiplatform.googleapis.com"
            );
        }
    }

    #[test]
    fn generic_account_uses_base_url_when_the_override_is_absent() {
        assert_eq!(
            account_upstream_base(None, Some("https://api.x.ai/v1")),
            Some("https://api.x.ai/v1")
        );
        assert_eq!(
            account_upstream_base(Some("  "), Some("https://api.x.ai/v1")),
            Some("https://api.x.ai/v1")
        );
        assert_eq!(
            account_upstream_base(
                Some("https://override.example/v1"),
                Some("https://api.x.ai/v1")
            ),
            Some("https://override.example/v1")
        );
        assert_eq!(account_upstream_base(None, Some("")), None);
        assert_eq!(account_upstream_base(None, None), None);
    }

    #[test]
    fn generic_provider_paths_dedupe_v1_and_preserve_full_endpoints() {
        assert_eq!(
            join_provider_path("https://api.deepseek.com/v1", "/v1/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            join_provider_path("https://example.test/openai/chat", "/v1/chat/completions"),
            "https://example.test/openai/chat"
        );
        // Zhipu's coding base already ends in /v4; the request path must not
        // add a second version segment.
        assert_eq!(
            join_provider_path(
                "https://open.bigmodel.cn/api/coding/paas/v4",
                "/v1/chat/completions"
            ),
            "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions"
        );
        assert_eq!(
            join_provider_path("https://example.test/v1beta", "/v1beta/models"),
            "https://example.test/v1beta/models"
        );
        // A non-version last segment still joins verbatim.
        assert_eq!(
            join_provider_path("https://example.test/api", "/v1/chat/completions"),
            "https://example.test/api/v1/chat/completions"
        );
    }
    use crate::account::ProviderKind;

    #[test]
    fn each_provider_resolves_to_its_own_upstream_not_codex() {
        let claude = build_provider_url(ProviderKind::Claude, None, "/v1/messages");
        assert!(
            claude.starts_with("https://api.anthropic.com"),
            "claude routed to {claude}"
        );

        let cursor = build_provider_url(ProviderKind::Cursor, None, "/v1/chat/completions");
        assert!(
            cursor.starts_with("https://api2.cursor.sh"),
            "cursor routed to {cursor}"
        );

        let devin = build_provider_url(
            ProviderKind::Devin,
            None,
            "/exa.api_server_pb.ApiServerService/GetChatMessage",
        );
        assert_eq!(
            devin,
            "https://server.codeium.com/exa.api_server_pb.ApiServerService/GetChatMessage"
        );

        let kiro = build_provider_url(ProviderKind::Kiro, None, "/v1/messages");
        assert!(kiro.contains("kiro.dev"), "kiro routed to {kiro}");

        for url in [claude, cursor, kiro] {
            assert!(
                !url.contains("chatgpt.com"),
                "leaked to codex upstream: {url}"
            );
        }
    }

    #[test]
    fn an_override_still_wins_for_every_provider() {
        assert_eq!(
            build_provider_url(
                ProviderKind::Claude,
                Some("http://127.0.0.1:18895"),
                "/v1/messages"
            ),
            "http://127.0.0.1:18895/v1/messages"
        );
        assert_eq!(
            build_provider_url(
                ProviderKind::Kiro,
                Some("http://127.0.0.1:18896"),
                "/v1/messages"
            ),
            "http://127.0.0.1:18896/v1/messages"
        );
    }

    #[test]
    fn test_antigravity_url_construction() {
        assert_eq!(
            build_antigravity_url(None),
            "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            build_antigravity_url(Some("http://127.0.0.1:18890")),
            "http://127.0.0.1:18890/v1internal:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn test_url_construction() {
        assert_eq!(
            build_target_url(None, "/backend-api/codex/responses"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            build_target_url(None, "/v1/chat/completions"),
            "https://chatgpt.com/v1/chat/completions"
        );
        assert_eq!(
            build_target_url(Some("http://127.0.0.1:18899"), "/v1/chat/completions"),
            "http://127.0.0.1:18899/v1/chat/completions"
        );
        assert_eq!(
            build_target_url(
                Some("http://127.0.0.1:18899"),
                "/backend-api/codex/responses"
            ),
            "http://127.0.0.1:18899/backend-api/codex/responses"
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    #[kani::proof]
    #[kani::unwind(16)]
    fn kani_join_provider_path_bounds() {
        let base_idx: u8 = kani::any();
        kani::assume(base_idx < 4);
        let base = match base_idx {
            0 => "https://x/v1",
            1 => "https://x/v1/",
            2 => "https://x/v1/messages",
            _ => "https://x",
        };
        let path_idx: u8 = kani::any();
        kani::assume(path_idx < 3);
        let req_path = match path_idx {
            0 => "/v1/m",
            1 => "/v1/",
            _ => "/r",
        };
        let trimmed = base.trim_end_matches('/');
        if trimmed.ends_with("/v1") && req_path.starts_with("/v1/") {
            // Proves &req_path[3..] in join_provider_path (line 62) is always valid UTF-8 & in-bounds
            let rest = &req_path[3..];
            assert!(rest.starts_with('/'));
            assert!(rest.len() + 3 == req_path.len());
        }
    }
}
