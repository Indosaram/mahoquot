use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use mahoquot_gateway::account::{AccountMember, ProviderAccount};
use mahoquot_gateway::scheduler::{SchedulerRegistry, SchedulerSettings};
use mahoquot_gateway::usage::{AccountUsage, QuotaWindow};
use mahoquot_providers::CodexAccount;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn usage(remaining_percent: u8, reset_at_unix: i64) -> AccountUsage {
    AccountUsage {
        primary: QuotaWindow {
            used_percent: Some(100.0 - f64::from(remaining_percent)),
            reset_at_unix: Some(reset_at_unix),
            ..QuotaWindow::default()
        },
        observed_at_unix: Some(now_unix()),
        ..AccountUsage::default()
    }
}

fn make_member(id: &str) -> Arc<AccountMember> {
    let member = Arc::new(AccountMember::for_test_with_id(
        id,
        ProviderAccount::Codex(CodexAccount::default()),
    ));
    member.set_usage(usage(80, now_unix() + 3600));
    member
}

#[test]
fn reconcile_skips_reserved_accounts_and_prevents_starvation() {
    let root = std::env::temp_dir().join(format!(
        "mahoquot-f001-scheduler-reservation-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let result = std::panic::catch_unwind(|| {
        let members = vec![make_member("A"), make_member("B")];
        let registry = SchedulerRegistry::load(&root.join("config.yaml"), &members);

        let settings = SchedulerSettings {
            enabled: true,
            priorities: BTreeMap::from([("A".to_string(), 0), ("B".to_string(), 1)]),
        };
        let snapshot = registry.update_settings(settings, &members).unwrap();
        assert_eq!(snapshot.selected.as_deref(), Some("A"));
        assert!(!snapshot.fail_open);
        assert!(registry.permits("A"));
        assert!(!registry.permits("B"));

        // Reserving A must cause reconcile to select B instead of starving it.
        registry.reserve("inst-1", "A").unwrap();
        registry.reconcile(&members);
        let snapshot = registry.snapshot();
        assert_ne!(snapshot.selected.as_deref(), Some("A"));
        assert_eq!(snapshot.selected.as_deref(), Some("B"));
        assert!(!snapshot.fail_open);
        assert_eq!(snapshot.order, vec!["B".to_string()]);
        assert!(!registry.permits("A"));
        assert!(registry.permits("B"));

        // When both A and B are reserved, reconcile fails open, yet permits()
        // still returns false for both reserved accounts.
        registry.reserve("inst-2", "B").unwrap();
        registry.reconcile(&members);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.selected, None);
        assert!(snapshot.fail_open);
        assert!(snapshot.order.is_empty());
        assert!(!registry.permits("A"));
        assert!(!registry.permits("B"));

        // Releasing A allows reconcile to select A again.
        assert!(registry.release("inst-1"));
        registry.reconcile(&members);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.selected.as_deref(), Some("A"));
        assert!(!snapshot.fail_open);
        assert_eq!(snapshot.order, vec!["A".to_string()]);
        assert!(registry.permits("A"));
        assert!(!registry.permits("B"));
    });

    let _ = std::fs::remove_dir_all(&root);
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}
