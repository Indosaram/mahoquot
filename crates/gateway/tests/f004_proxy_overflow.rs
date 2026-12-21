use mahoquot_gateway::proxy_policy::format_session_proxy_url;
use reqwest::Url;

#[test]
fn f004_format_session_proxy_url_no_overflow() {
    let base = "http://127.0.0.1:3128";
    let member_id = "user-overflow-test";
    let now_values = [u64::MAX, u64::MAX - 1, 0];
    let ttl_values = [21_600, 1, 0];

    for &now_unix in &now_values {
        for &ttl_secs in &ttl_values {
            let formatted = format_session_proxy_url(base, member_id, true, ttl_secs, now_unix);
            let parsed = Url::parse(&formatted).expect("formatted proxy URL should be valid");
            assert_eq!(parsed.scheme(), "http");
            assert_eq!(parsed.host_str(), Some("127.0.0.1"));
            assert_eq!(parsed.port(), Some(3128));
            assert_eq!(parsed.path(), "/");
            assert_eq!(parsed.password(), Some("x"));

            assert!(
                formatted.starts_with("http://sess=user-overflow-test"),
                "unexpected formatted URL prefix: {formatted}"
            );
            assert!(
                formatted.ends_with(";any=1:x@127.0.0.1:3128/"),
                "unexpected formatted URL suffix: {formatted}"
            );
            if ttl_secs > 0 {
                assert!(
                    formatted.contains("-b"),
                    "expected bucketed URL for ttl_secs={ttl_secs}: {formatted}"
                );
                let bucket_part = formatted
                    .strip_prefix("http://sess=user-overflow-test-b")
                    .and_then(|s| s.strip_suffix(";any=1:x@127.0.0.1:3128/"))
                    .expect("expected bucket format");
                let _bucket: u64 = bucket_part.parse().expect("bucket should be a valid u64");
            } else {
                assert_eq!(
                    formatted,
                    "http://sess=user-overflow-test;any=1:x@127.0.0.1:3128/"
                );
            }
        }
    }
}

#[test]
fn f004_format_session_proxy_url_saturates_at_max() {
    let base = "http://127.0.0.1:3128";
    let member_id = "user-overflow-test";
    let ttl_secs = 21_600;

    let formatted = format_session_proxy_url(base, member_id, true, ttl_secs, u64::MAX);
    let expected_bucket = u64::MAX / ttl_secs;
    assert_eq!(
        formatted,
        format!("http://sess=user-overflow-test-b{expected_bucket};any=1:x@127.0.0.1:3128/")
    );
}
