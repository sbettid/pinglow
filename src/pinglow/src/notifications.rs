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
    let (next, alert) = decide(previous, &result.status, &policy);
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

    match alert {
        Some(Alert::Status) => send_check_notification(result, None, http_client).await?,
        Some(Alert::Flapping) => {
            let mut flapping = result.clone();
            flapping.output = format!(
                "FLAPPING: notifications are paused until the check settles.\n{}",
                result.output
            );
            send_check_notification(&flapping, None, http_client).await?
        }
        None => {}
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum Alert {
    /// Report the current status of the check
    Status,
    /// Tell once that notifications are paused because the check is flapping
    Flapping,
}

/// Returns the state to persist and whether a notification has to be sent
fn decide(
    previous: NotificationState,
    result_status: &CheckResultStatus,
    policy: &NotificationPolicy,
) -> (NotificationState, Option<Alert>) {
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

    // Flapping ends once a status repeats. An OK also has to be confirmed by the
    // recovery threshold, so that the end of the flapping is always reported
    let settled = previous_status == Some(status_number)
        && !matches!(result_status, CheckResultStatus::Pending)
        && (!matches!(result_status, CheckResultStatus::Ok)
            || recovery_count as u64 >= policy.recovery_threshold);
    let was_flapping = flapping;
    let flapping = !settled && (flapping || transitions as u64 >= policy.flapping_threshold);
    let flapping_started = flapping && !was_flapping;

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
    // While flapping, a recovery is only reported once it has settled
    let should_notify_recovery = matches!(result_status, CheckResultStatus::Ok)
        && recovery_count as u64 >= policy.recovery_threshold
        && ((notified && !flapping) || (was_flapping && settled));
    // After the flapping message, a failure that persists has to be sent again
    let persisted_notified = if notify_bad {
        true
    } else if should_notify_recovery || flapping_started {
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
    let alert = if notify_bad || should_notify_recovery {
        Some(Alert::Status)
    } else if flapping_started {
        Some(Alert::Flapping)
    } else {
        None
    };
    (next, alert)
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

    use super::{decide, status_severity, Alert, NotificationState};
    use CheckResultStatus::{Critical, Ok, Pending, Stale, Warning};

    /// Feeds the statuses in order, one character per result:
    /// `N` status notification, `F` flapping notification, `.` nothing
    fn run(failure: u64, recovery: u64, flapping: u64, statuses: &[CheckResultStatus]) -> String {
        let policy = NotificationPolicy {
            failure_threshold: failure,
            recovery_threshold: recovery,
            flapping_threshold: flapping,
            ..NotificationPolicy::default()
        };
        let mut state = NotificationState::default();
        statuses
            .iter()
            .map(|status| {
                let (next, alert) = decide(state, status, &policy);
                state = next;
                match alert {
                    Some(Alert::Status) => 'N',
                    Some(Alert::Flapping) => 'F',
                    None => '.',
                }
            })
            .collect()
    }

    #[test]
    fn alternating_results_notify_flapping_once_then_stay_quiet() {
        let statuses = [Ok, Critical, Ok, Critical, Ok, Critical, Ok, Critical];
        assert_eq!(run(1, 1, 3, &statuses), ".NNF....");
    }

    #[test]
    fn flapping_is_detected_with_a_higher_failure_threshold() {
        let statuses = [Ok, Critical, Ok, Critical, Ok];
        assert_eq!(run(3, 1, 3, &statuses), "...F.");
    }

    #[test]
    fn flapping_threshold_is_respected() {
        let statuses = [Ok, Critical, Ok, Critical, Ok];
        assert_eq!(run(1, 1, 2, &statuses), ".NF..");
        assert_eq!(run(1, 1, 5, &statuses), ".NNNN");
    }

    #[test]
    fn flapping_between_bad_states_is_detected() {
        let statuses = [Ok, Warning, Critical, Warning, Warning];
        assert_eq!(run(1, 1, 3, &statuses), ".NNFN");
    }

    #[test]
    fn settling_on_ok_sends_a_recovery() {
        let statuses = [Ok, Critical, Ok, Critical, Ok, Ok, Ok];
        assert_eq!(run(1, 1, 3, &statuses), ".NNF.N.");
    }

    #[test]
    fn settling_on_ok_waits_for_the_recovery_threshold() {
        let statuses = [Ok, Critical, Ok, Critical, Ok, Ok, Ok, Ok];
        assert_eq!(run(1, 3, 3, &statuses), ".N.F..N.");
    }

    #[test]
    fn settling_on_a_failure_notifies_it() {
        let statuses = [Ok, Critical, Ok, Critical, Critical, Critical];
        assert_eq!(run(1, 1, 3, &statuses), ".NNFN.");
        assert_eq!(run(3, 1, 3, &statuses), "...F.N");
    }

    #[test]
    fn flapping_can_start_again_after_settling() {
        let statuses = [Ok, Critical, Ok, Critical, Ok, Ok, Critical, Ok, Critical];
        assert_eq!(run(1, 1, 3, &statuses), ".NNF.NNNF");
    }

    #[test]
    fn isolated_failures_are_not_flapping() {
        let statuses = [Ok, Critical, Ok, Ok, Critical, Ok];
        assert_eq!(run(1, 1, 3, &statuses), ".NN.NN");
    }

    #[test]
    fn pending_results_do_not_count_as_transitions() {
        let statuses = [Ok, Pending, Ok, Pending, Ok];
        assert_eq!(run(1, 1, 3, &statuses), ".....");
    }

    #[test]
    fn stale_is_still_notified_while_flapping() {
        let statuses = [Ok, Critical, Ok, Critical, Stale, Critical];
        assert_eq!(run(1, 1, 3, &statuses), ".NNFNN");
    }

    #[test]
    fn stale_is_notified_without_waiting_for_the_failure_threshold() {
        assert_eq!(run(3, 1, 3, &[Ok, Stale, Ok]), ".NN");
    }

    #[test]
    fn bad_result_after_stale_is_notified_once() {
        assert_eq!(run(3, 1, 3, &[Ok, Stale, Critical, Critical]), ".NN.");
    }

    #[test]
    fn stale_after_a_notified_failure_and_back_is_notified() {
        let statuses = [Critical, Critical, Critical, Stale, Critical];
        assert_eq!(run(3, 1, 3, &statuses), "..NNN");
    }

    #[test]
    fn failures_still_need_the_failure_threshold() {
        assert_eq!(run(3, 1, 3, &[Ok, Critical, Critical, Critical]), "...N");
    }

    #[test]
    fn stale_and_error_severity_rank_above_warning_and_critical() {
        assert!(status_severity(5) > status_severity(3));
        assert!(status_severity(3) > status_severity(2));
        assert!(status_severity(2) > status_severity(1));
    }
}
