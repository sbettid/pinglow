use anyhow::Error;
use pinglow_common::{CheckResult, CheckResultStatus, NotificationPolicy};
use tokio_postgres::Client;

use crate::send_check_notification;

pub async fn evaluate(
    result: &CheckResult,
    db_client: &std::sync::Arc<Client>,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    if crate::notification_mute_state(
        result.mute_notifications,
        result.mute_notifications_until,
        chrono::Utc::now(),
    )
    .unwrap_or(false)
    {
        return Ok(());
    }

    let policy = result.notification_policy.clone().unwrap_or_default();
    let row = db_client
        .query_opt(
            "SELECT status, failure_count, recovery_count, transitions, flapping, notified FROM check_notification_state WHERE check_name = $1",
            &[&result.check_name],
        )
        .await?;

    let previous = NotificationState {
        status: row.as_ref().and_then(|row| row.get("status")),
        failure_count: row.as_ref().map_or(0, |row| row.get("failure_count")),
        recovery_count: row.as_ref().map_or(0, |row| row.get("recovery_count")),
        transitions: row.as_ref().map_or(0, |row| row.get("transitions")),
        flapping: row.as_ref().is_some_and(|row| row.get("flapping")),
        notified: row.as_ref().is_some_and(|row| row.get("notified")),
    };
    let (next, notify) = decide(previous, &result.status, &policy);
    let status_number = result.status.to_number();

    db_client
        .execute(
            "INSERT INTO check_notification_state (check_name,status,failure_count,recovery_count,transitions,flapping,notified,updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,NOW())
             ON CONFLICT (check_name) DO UPDATE SET status=EXCLUDED.status,failure_count=EXCLUDED.failure_count,
             recovery_count=EXCLUDED.recovery_count,transitions=EXCLUDED.transitions,flapping=EXCLUDED.flapping,
             notified=EXCLUDED.notified,updated_at=NOW()",
            &[
                &result.check_name,
                &status_number,
                &next.failure_count,
                &next.recovery_count,
                &next.transitions,
                &next.flapping,
                &next.notified,
            ],
        )
        .await?;

    if notify {
        send_check_notification(result, None, http_client).await?;
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Copy)]
struct NotificationState {
    status: Option<i16>,
    failure_count: i32,
    recovery_count: i32,
    transitions: i32,
    flapping: bool,
    notified: bool,
}

/// Returns the state to persist and whether a notification has to be sent
fn decide(
    previous: NotificationState,
    result_status: &CheckResultStatus,
    policy: &NotificationPolicy,
) -> (NotificationState, bool) {
    let NotificationState {
        status: previous_status,
        failure_count,
        recovery_count,
        transitions,
        flapping,
        notified,
    } = previous;

    let status_number = result_status.to_number();
    let bad = !matches!(
        result_status,
        CheckResultStatus::Ok | CheckResultStatus::Pending
    );
    let status_changed = previous_status.is_some_and(|status| status != status_number);
    let stale = matches!(result_status, CheckResultStatus::Stale);
    let was_stale = previous_status == Some(CheckResultStatus::Stale.to_number());
    let count_transition = status_changed
        && !stale
        && !was_stale
        && previous_status != Some(CheckResultStatus::Pending.to_number())
        && status_number != CheckResultStatus::Pending.to_number();
    // Going stale, or coming back from it, neither adds to nor resets flapping
    let transitions = if count_transition {
        transitions + 1
    } else if stale || was_stale {
        transitions
    } else {
        0
    };
    // Flapping lasts until the same status is received twice in a row
    let stable = previous_status == Some(status_number);
    let was_flapping = flapping;
    let flapping = !stable && (flapping || transitions as u64 >= policy.flapping_threshold);

    // Stale has its own threshold and does not count as a failure
    let (failure_count, recovery_count) = if stale {
        (0, 0)
    } else if status_changed || previous_status.is_none() {
        if bad {
            let previous_was_bad = previous_status.is_some_and(|status| {
                status != CheckResultStatus::Ok.to_number()
                    && status != CheckResultStatus::Pending.to_number()
            });
            (
                if previous_was_bad {
                    failure_count + 1
                } else {
                    1
                },
                0,
            )
        } else if matches!(result_status, CheckResultStatus::Ok) {
            (0, 1)
        } else {
            (0, 0)
        }
    } else if bad {
        (failure_count + 1, 0)
    } else if matches!(result_status, CheckResultStatus::Ok) {
        (0, recovery_count + 1)
    } else {
        (0, 0)
    };

    // stale.rs only reports Stale once its threshold is reached, once per period
    let should_notify_stale = stale;
    // A bad result following a notified stale period is always news
    let should_notify_after_stale = bad && !stale && was_stale;
    let should_notify_failure =
        bad && !stale && !flapping && !notified && failure_count as u64 >= policy.failure_threshold;
    let should_notify_escalation = bad
        && !stale
        && !flapping
        && notified
        && previous_status
            .is_some_and(|previous| status_severity(status_number) > status_severity(previous));
    let notify_bad = should_notify_stale
        || should_notify_after_stale
        || should_notify_failure
        || should_notify_escalation;
    // A single OK does not end flapping, so its recovery has to wait
    let should_notify_recovery = matches!(result_status, CheckResultStatus::Ok)
        && recovery_count as u64 >= policy.recovery_threshold
        && ((notified && !flapping) || (was_flapping && stable));
    let persisted_notified = if notify_bad {
        true
    } else if should_notify_recovery {
        false
    } else {
        notified
    };

    let next = NotificationState {
        status: Some(status_number),
        failure_count,
        recovery_count,
        transitions,
        flapping,
        notified: persisted_notified,
    };
    (next, notify_bad || should_notify_recovery)
}

fn status_severity(status: i16) -> i16 {
    match status {
        1 => 1,
        2 => 2,
        3 => 3,
        5 => 4,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use pinglow_common::{CheckResultStatus, NotificationPolicy};

    use super::{decide, status_severity, NotificationState};
    use CheckResultStatus::{Critical, Ok, Stale};

    /// Feeds the statuses in order and returns which of them were notified
    fn notifications(statuses: &[CheckResultStatus]) -> Vec<bool> {
        let policy = NotificationPolicy {
            failure_threshold: 3,
            ..NotificationPolicy::default()
        };
        let mut state = NotificationState::default();
        statuses
            .iter()
            .map(|status| {
                let (next, notify) = decide(state, status, &policy);
                state = next;
                notify
            })
            .collect()
    }

    #[test]
    fn stale_is_notified_without_waiting_for_the_failure_threshold() {
        assert_eq!(notifications(&[Ok, Stale, Ok]), [false, true, true]);
    }

    #[test]
    fn bad_result_after_stale_is_notified_once() {
        assert_eq!(
            notifications(&[Ok, Stale, Critical, Critical]),
            [false, true, true, false]
        );
    }

    #[test]
    fn stale_after_a_notified_failure_and_back_is_notified() {
        assert_eq!(
            notifications(&[Critical, Critical, Critical, Stale, Critical]),
            [false, false, true, true, true]
        );
    }

    fn with_defaults(statuses: &[CheckResultStatus]) -> Vec<bool> {
        let mut state = NotificationState::default();
        statuses
            .iter()
            .map(|status| {
                let (next, notify) = decide(state, status, &NotificationPolicy::default());
                state = next;
                notify
            })
            .collect()
    }

    #[test]
    fn alternating_results_are_suppressed_as_flapping() {
        assert_eq!(
            with_defaults(&[Ok, Critical, Ok, Critical, Ok, Critical, Ok, Ok]),
            [false, true, true, false, false, false, false, true]
        );
    }

    #[test]
    fn failure_persisting_after_flapping_is_notified() {
        assert_eq!(
            with_defaults(&[Ok, Critical, Ok, Critical, Critical, Critical]),
            [false, true, true, false, true, false]
        );
    }

    #[test]
    fn isolated_failures_are_not_flapping() {
        assert_eq!(
            with_defaults(&[Ok, Critical, Ok, Ok, Critical, Ok]),
            [false, true, true, false, true, true]
        );
    }

    #[test]
    fn failures_still_need_the_failure_threshold() {
        assert_eq!(
            notifications(&[Ok, Critical, Critical, Critical]),
            [false, false, false, true]
        );
    }

    #[test]
    fn stale_and_error_severity_rank_above_warning_and_critical() {
        assert!(status_severity(5) > status_severity(3));
        assert!(status_severity(3) > status_severity(2));
        assert!(status_severity(2) > status_severity(1));
    }
}
