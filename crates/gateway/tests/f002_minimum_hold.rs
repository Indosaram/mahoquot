use mahoquot_gateway::scheduler::algorithm::{
    is_candidate_eligible, select_candidate, Candidate, WindowActivity,
    EXHAUSTION_RECOVER_PERCENT, MINIMUM_HOLD_SECS,
};

const NOW: i64 = 1_000_000;

fn candidate(key: &'static str) -> Candidate<'static> {
    Candidate {
        key,
        manually_disabled: false,
        manual_priority: None,
        remaining_percent: Some(50),
        reset_at_unix: Some(NOW + 60 * 60),
        window_activity: WindowActivity::Active,
        exhausted_since_unix: None,
    }
}

#[test]
fn exhausted_candidate_with_high_remaining_is_held_during_minimum_hold() {
    let mut held = candidate("held");
    held.remaining_percent = Some(80);
    held.exhausted_since_unix = Some(NOW - MINIMUM_HOLD_SECS + 1);
    held.reset_at_unix = Some(NOW + 1);

    assert!(!is_candidate_eligible(&held, NOW));
    assert_eq!(select_candidate(&[held.clone()], NOW), None);

    let available = candidate("available");
    assert_eq!(
        select_candidate(&[held, available], NOW).map(|c| c.key),
        Some("available")
    );
}

#[test]
fn exhausted_candidate_becomes_eligible_after_minimum_hold_and_recovery_margin() {
    let mut recovered = candidate("recovered");
    recovered.remaining_percent = Some(EXHAUSTION_RECOVER_PERCENT + 1);
    recovered.exhausted_since_unix = Some(NOW - MINIMUM_HOLD_SECS);
    recovered.reset_at_unix = Some(NOW + 1);

    let available = candidate("available");

    assert!(is_candidate_eligible(&recovered, NOW));
    assert_eq!(
        select_candidate(&[recovered, available], NOW).map(|c| c.key),
        Some("recovered")
    );
}

#[test]
fn exhausted_candidate_after_minimum_hold_still_respects_recovery_hysteresis() {
    let mut at_threshold = candidate("at-threshold");
    at_threshold.remaining_percent = Some(EXHAUSTION_RECOVER_PERCENT);
    at_threshold.exhausted_since_unix = Some(NOW - MINIMUM_HOLD_SECS);
    at_threshold.reset_at_unix = Some(NOW + 1);

    let available = candidate("available");

    assert!(!is_candidate_eligible(&at_threshold, NOW));
    assert_eq!(select_candidate(&[at_threshold.clone()], NOW), None);
    assert_eq!(
        select_candidate(&[at_threshold, available], NOW).map(|c| c.key),
        Some("available")
    );
}
