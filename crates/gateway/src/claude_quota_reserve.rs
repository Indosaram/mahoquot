use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::account::AccountMember;
use crate::claude_reset_order::is_claude_subscription;
use crate::usage::{AccountUsage, QuotaWindow};

pub const DEFAULT_RESERVE_FIVE_HOUR_PERCENT: f64 = 30.0;
pub const DEFAULT_RESERVE_WEEKLY_PERCENT: f64 = 30.0;
pub const DEFAULT_WEEKLY_DRAIN_LEAD_HOURS: f64 = 30.0;
pub const DEFAULT_FINAL_FULL_DRAIN_LEAD_HOURS: f64 = 3.0;
pub const MAX_WEEKLY_WINDOW_HOURS: f64 = 168.0;

const FIVE_HOURS_SECS: f64 = 5.0 * 3600.0;
const CEILING_EPSILON: f64 = 1e-6;

fn default_reserve_five_hour_percent() -> f64 {
    DEFAULT_RESERVE_FIVE_HOUR_PERCENT
}

fn default_reserve_weekly_percent() -> f64 {
    DEFAULT_RESERVE_WEEKLY_PERCENT
}

fn default_weekly_drain_lead_hours() -> f64 {
    DEFAULT_WEEKLY_DRAIN_LEAD_HOURS
}

fn default_final_full_drain_lead_hours() -> f64 {
    DEFAULT_FINAL_FULL_DRAIN_LEAD_HOURS
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClaudeQuotaReservePolicy {
    #[serde(
        rename = "reserve-five-hour-percent",
        default = "default_reserve_five_hour_percent"
    )]
    pub reserve_five_hour_percent: f64,
    #[serde(
        rename = "reserve-weekly-percent",
        default = "default_reserve_weekly_percent"
    )]
    pub reserve_weekly_percent: f64,
    #[serde(
        rename = "weekly-drain-lead-hours",
        default = "default_weekly_drain_lead_hours"
    )]
    pub weekly_drain_lead_hours: f64,
    #[serde(
        rename = "final-full-drain-lead-hours",
        default = "default_final_full_drain_lead_hours"
    )]
    pub final_full_drain_lead_hours: f64,
    /// Unix timestamp until which the reserve is temporarily released. The
    /// policy stays in the config (so custom values survive a release) but
    /// holds nothing while `now < suspended_until`; once the deadline passes
    /// the ceilings apply again with no further write.
    #[serde(
        rename = "suspended-until",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub suspended_until: Option<i64>,
}

impl Default for ClaudeQuotaReservePolicy {
    fn default() -> Self {
        Self {
            reserve_five_hour_percent: DEFAULT_RESERVE_FIVE_HOUR_PERCENT,
            reserve_weekly_percent: DEFAULT_RESERVE_WEEKLY_PERCENT,
            weekly_drain_lead_hours: DEFAULT_WEEKLY_DRAIN_LEAD_HOURS,
            final_full_drain_lead_hours: DEFAULT_FINAL_FULL_DRAIN_LEAD_HOURS,
            suspended_until: None,
        }
    }
}

impl ClaudeQuotaReservePolicy {
    pub fn validate(&self) -> Result<(), String> {
        if !self.reserve_five_hour_percent.is_finite()
            || !(0.0..=100.0).contains(&self.reserve_five_hour_percent)
        {
            return Err("reserve-five-hour-percent must be between 0 and 100".to_string());
        }
        if !self.reserve_weekly_percent.is_finite()
            || !(0.0..=100.0).contains(&self.reserve_weekly_percent)
        {
            return Err("reserve-weekly-percent must be between 0 and 100".to_string());
        }
        if !self.weekly_drain_lead_hours.is_finite()
            || !(0.0..=MAX_WEEKLY_WINDOW_HOURS).contains(&self.weekly_drain_lead_hours)
        {
            return Err("weekly-drain-lead-hours must be between 0 and 168".to_string());
        }
        if !self.final_full_drain_lead_hours.is_finite()
            || !(0.0..=MAX_WEEKLY_WINDOW_HOURS).contains(&self.final_full_drain_lead_hours)
        {
            return Err("final-full-drain-lead-hours must be between 0 and 168".to_string());
        }
        if self.suspended_until.is_some_and(|until| until < 0) {
            return Err("suspended-until must be a unix timestamp at or after 0".to_string());
        }
        Ok(())
    }

    /// Whether the policy is temporarily released at `now_unix`. A suspended
    /// policy keeps its numbers but holds nothing until the deadline passes.
    pub fn is_suspended(&self, now_unix: i64) -> bool {
        self.suspended_until.is_some_and(|until| until > now_unix)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeQuotaReservePhase {
    Normal,
    WeeklyDrain,
    FinalFullDrain,
    Suspended,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ClaudeQuotaReserveStatus {
    pub phase: ClaudeQuotaReservePhase,
    pub held: bool,
    pub five_hour_ceiling_percent: f64,
    pub weekly_ceiling_percent: f64,
    pub suspended_until: Option<i64>,
}

fn live_window_used_percent(window: &QuotaWindow, now_unix: i64) -> Option<f64> {
    let used = window.used_percent?;
    if window.reset_at_unix.is_some_and(|reset| reset <= now_unix) {
        return Some(0.0);
    }
    Some(used.clamp(0.0, 100.0))
}

fn stepped_stage_one_weekly_reserve(
    base_reserve_percent: f64,
    remaining_secs: f64,
    weekly_lead_secs: f64,
    final_lead_secs: f64,
) -> f64 {
    let span_secs = (weekly_lead_secs - final_lead_secs).max(0.0);
    if span_secs <= 0.0 {
        return 0.0;
    }
    let total_steps = (span_secs / FIVE_HOURS_SECS).round().max(1.0) as u32;
    let progressed_secs = (weekly_lead_secs - remaining_secs).clamp(0.0, span_secs);
    let raw_step = ((progressed_secs / span_secs) * f64::from(total_steps)).floor() as u32 + 1;
    let step = raw_step.clamp(1, total_steps);
    if final_lead_secs > 0.0 {
        base_reserve_percent * f64::from(total_steps + 1 - step) / f64::from(total_steps + 1)
    } else {
        base_reserve_percent * f64::from(total_steps - step) / f64::from(total_steps)
    }
}

pub fn policy_for_member<'a>(
    reserves: &'a BTreeMap<String, ClaudeQuotaReservePolicy>,
    member: &AccountMember,
) -> Option<&'a ClaudeQuotaReservePolicy> {
    if reserves.is_empty() || !is_claude_subscription(member) || member.is_nekos_relay() {
        return None;
    }
    let id = member.id.as_str();
    if let Some(policy) = reserves.get(id) {
        return Some(policy);
    }
    if let Some((_, policy)) = reserves
        .iter()
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(id))
    {
        return Some(policy);
    }
    let email = member.email()?;
    let email = email.trim();
    if email.is_empty() {
        return None;
    }
    if let Some(policy) = reserves.get(email) {
        return Some(policy);
    }
    reserves
        .iter()
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(email))
        .map(|(_, policy)| policy)
}

pub fn evaluate_policy(
    policy: &ClaudeQuotaReservePolicy,
    usage: &AccountUsage,
    now_unix: i64,
) -> ClaudeQuotaReserveStatus {
    if policy.is_suspended(now_unix) {
        return ClaudeQuotaReserveStatus {
            phase: ClaudeQuotaReservePhase::Suspended,
            held: false,
            five_hour_ceiling_percent: 100.0,
            weekly_ceiling_percent: 100.0,
            suspended_until: policy.suspended_until,
        };
    }
    let five_hour_used = live_window_used_percent(&usage.primary, now_unix);
    let weekly_used = live_window_used_percent(&usage.secondary, now_unix);
    let active_weekly_reset = usage
        .secondary
        .reset_at_unix
        .filter(|&reset| reset > now_unix);

    let final_lead_secs = policy.final_full_drain_lead_hours.max(0.0) * 3600.0;
    let weekly_lead_secs = policy.weekly_drain_lead_hours.max(0.0) * 3600.0;
    let normal_five_hour_ceiling = (100.0 - policy.reserve_five_hour_percent).clamp(0.0, 100.0);
    let normal_weekly_ceiling = (100.0 - policy.reserve_weekly_percent).clamp(0.0, 100.0);

    let (phase, five_hour_ceiling_percent, weekly_ceiling_percent) = match active_weekly_reset {
        Some(weekly_reset) => {
            let remaining_secs = (weekly_reset - now_unix) as f64;
            if final_lead_secs > 0.0 && remaining_secs <= final_lead_secs {
                (ClaudeQuotaReservePhase::FinalFullDrain, 100.0, 100.0)
            } else if weekly_lead_secs > 0.0 && remaining_secs <= weekly_lead_secs {
                let effective_weekly_reserve = stepped_stage_one_weekly_reserve(
                    policy.reserve_weekly_percent.clamp(0.0, 100.0),
                    remaining_secs,
                    weekly_lead_secs,
                    final_lead_secs,
                );
                (
                    ClaudeQuotaReservePhase::WeeklyDrain,
                    normal_five_hour_ceiling,
                    (100.0 - effective_weekly_reserve).clamp(0.0, 100.0),
                )
            } else {
                (
                    ClaudeQuotaReservePhase::Normal,
                    normal_five_hour_ceiling,
                    normal_weekly_ceiling,
                )
            }
        }
        None => (
            ClaudeQuotaReservePhase::Normal,
            normal_five_hour_ceiling,
            normal_weekly_ceiling,
        ),
    };

    let five_hour_held = five_hour_ceiling_percent < 100.0
        && match five_hour_used {
            Some(used) => used + CEILING_EPSILON >= five_hour_ceiling_percent,
            None => true,
        };
    let weekly_held = weekly_ceiling_percent < 100.0
        && match weekly_used {
            Some(used) => used + CEILING_EPSILON >= weekly_ceiling_percent,
            None => true,
        };

    ClaudeQuotaReserveStatus {
        phase,
        held: five_hour_held || weekly_held,
        five_hour_ceiling_percent,
        weekly_ceiling_percent,
        suspended_until: None,
    }
}

pub fn evaluate_member(
    member: &AccountMember,
    reserves: &BTreeMap<String, ClaudeQuotaReservePolicy>,
    now_unix: i64,
) -> Option<ClaudeQuotaReserveStatus> {
    let policy = policy_for_member(reserves, member)?;
    let usage = member.usage_snapshot();
    Some(evaluate_policy(policy, &usage, now_unix))
}

pub fn is_held_by_reserve(
    member: &AccountMember,
    reserves: &BTreeMap<String, ClaudeQuotaReservePolicy>,
    now_unix: i64,
) -> bool {
    evaluate_member(member, reserves, now_unix).is_some_and(|status| status.held)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const HOUR: i64 = 3_600;

    fn usage(
        five_hour: Option<(f64, Option<i64>)>,
        weekly: Option<(f64, Option<i64>)>,
    ) -> AccountUsage {
        AccountUsage {
            primary: five_hour.map_or_else(QuotaWindow::default, |(used, reset)| QuotaWindow {
                used_percent: Some(used),
                window_minutes: Some(300),
                reset_at_unix: reset,
                limit_name: Some("Session".to_string()),
                ..Default::default()
            }),
            secondary: weekly.map_or_else(QuotaWindow::default, |(used, reset)| QuotaWindow {
                used_percent: Some(used),
                window_minutes: Some(10_080),
                reset_at_unix: reset,
                limit_name: Some("Weekly".to_string()),
                ..Default::default()
            }),
            observed_at_unix: Some(NOW),
            ..Default::default()
        }
    }

    #[test]
    fn normal_mode_protects_thirty_percent_on_both_windows() {
        let policy = ClaudeQuotaReservePolicy::default();

        let under = evaluate_policy(
            &policy,
            &usage(
                Some((69.0, Some(NOW + 2 * HOUR))),
                Some((69.0, Some(NOW + 96 * HOUR))),
            ),
            NOW,
        );
        assert_eq!(under.phase, ClaudeQuotaReservePhase::Normal);
        assert!(!under.held);

        let session_hit = evaluate_policy(
            &policy,
            &usage(
                Some((70.0, Some(NOW + 2 * HOUR))),
                Some((40.0, Some(NOW + 96 * HOUR))),
            ),
            NOW,
        );
        assert_eq!(session_hit.phase, ClaudeQuotaReservePhase::Normal);
        assert!(session_hit.held);

        let weekly_hit = evaluate_policy(
            &policy,
            &usage(
                Some((15.0, Some(NOW + 2 * HOUR))),
                Some((70.0, Some(NOW + 96 * HOUR))),
            ),
            NOW,
        );
        assert_eq!(weekly_hit.phase, ClaudeQuotaReservePhase::Normal);
        assert!(weekly_hit.held);
    }

    #[test]
    fn unpolled_usage_fails_closed_when_reserve_is_configured() {
        let policy = ClaudeQuotaReservePolicy::default();
        let status = evaluate_policy(&policy, &AccountUsage::default(), NOW);
        assert!(status.held);
    }

    #[test]
    fn stage_one_steps_weekly_ceiling_monotonically_while_preserving_five_hour_reserve() {
        let policy = ClaudeQuotaReservePolicy::default();

        let step_one = evaluate_policy(
            &policy,
            &usage(
                Some((45.0, Some(NOW + 2 * HOUR))),
                Some((72.0, Some(NOW + 28 * HOUR))),
            ),
            NOW,
        );
        assert_eq!(step_one.phase, ClaudeQuotaReservePhase::WeeklyDrain);
        assert_eq!(step_one.weekly_ceiling_percent, 75.0);
        assert_eq!(step_one.five_hour_ceiling_percent, 70.0);
        assert!(!step_one.held);

        let heavy_human_week_still_protected = evaluate_policy(
            &policy,
            &usage(
                Some((20.0, Some(NOW + 2 * HOUR))),
                Some((88.0, Some(NOW + 24 * HOUR))),
            ),
            NOW,
        );
        assert_eq!(
            heavy_human_week_still_protected.phase,
            ClaudeQuotaReservePhase::WeeklyDrain
        );
        assert_eq!(
            heavy_human_week_still_protected.weekly_ceiling_percent,
            80.0
        );
        assert!(heavy_human_week_still_protected.held);

        let late_stage_one_unlocks_up_to_ninety_five = evaluate_policy(
            &policy,
            &usage(
                Some((20.0, Some(NOW + 2 * HOUR))),
                Some((88.0, Some(NOW + 6 * HOUR))),
            ),
            NOW,
        );
        assert_eq!(
            late_stage_one_unlocks_up_to_ninety_five.weekly_ceiling_percent,
            95.0
        );
        assert!(!late_stage_one_unlocks_up_to_ninety_five.held);

        let five_hour_still_protected = evaluate_policy(
            &policy,
            &usage(
                Some((70.0, Some(NOW + 2 * HOUR))),
                Some((72.0, Some(NOW + 6 * HOUR))),
            ),
            NOW,
        );
        assert!(five_hour_still_protected.held);
    }

    #[test]
    fn stage_two_releases_both_windows_and_restores_protection_on_reset_rollover() {
        let policy = ClaudeQuotaReservePolicy::default();

        let final_drain = evaluate_policy(
            &policy,
            &usage(
                Some((85.0, Some(NOW + 4 * HOUR))),
                Some((96.0, Some(NOW + 150 * 60))),
            ),
            NOW,
        );
        assert_eq!(final_drain.phase, ClaudeQuotaReservePhase::FinalFullDrain);
        assert_eq!(final_drain.five_hour_ceiling_percent, 100.0);
        assert_eq!(final_drain.weekly_ceiling_percent, 100.0);
        assert!(!final_drain.held);

        let after_weekly_reset = evaluate_policy(
            &policy,
            &usage(Some((85.0, Some(NOW + HOUR))), Some((96.0, Some(NOW - 1)))),
            NOW,
        );
        assert_eq!(after_weekly_reset.phase, ClaudeQuotaReservePhase::Normal);
        assert!(after_weekly_reset.held);

        let after_both_resets = evaluate_policy(
            &policy,
            &usage(Some((85.0, Some(NOW - 1))), Some((96.0, Some(NOW - 1)))),
            NOW,
        );
        assert!(!after_both_resets.held);
    }
}
