use anyhow::Error;
use pinglow_common::{CheckResult, CheckResultStatus};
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

    let previous_status: Option<i16> = row.as_ref().and_then(|row| row.get("status"));
    let failure_count: i32 = row
        .as_ref()
        .map(|row| row.get("failure_count"))
        .unwrap_or(0);
    let recovery_count: i32 = row
        .as_ref()
        .map(|row| row.get("recovery_count"))
        .unwrap_or(0);
    let transitions: i32 = row.as_ref().map(|row| row.get("transitions")).unwrap_or(0);
    let flapping: bool = row.as_ref().map(|row| row.get("flapping")).unwrap_or(false);
    let notified: bool = row.as_ref().map(|row| row.get("notified")).unwrap_or(false);

    let status_number = result.status.to_number();
    let bad = !matches!(
        result.status,
        CheckResultStatus::Ok | CheckResultStatus::Pending
    );
    let status_changed = previous_status.is_some_and(|status| status != status_number);
    let count_transition = status_changed
        && previous_status != Some(CheckResultStatus::Pending.to_number())
        && status_number != CheckResultStatus::Pending.to_number();
    let transitions = if count_transition { transitions + 1 } else { 0 };
    let flapping = flapping || transitions as u64 >= policy.flapping_threshold;

    let (failure_count, recovery_count) = if status_changed || previous_status.is_none() {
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
        } else if matches!(result.status, CheckResultStatus::Ok) {
            (0, 1)
        } else {
            (0, 0)
        }
    } else if bad {
        (failure_count + 1, 0)
    } else if matches!(result.status, CheckResultStatus::Ok) {
        (0, recovery_count + 1)
    } else {
        (0, 0)
    };

    let should_notify_failure =
        bad && !flapping && !notified && failure_count as u64 >= policy.failure_threshold;
    let should_notify_escalation = bad
        && !flapping
        && notified
        && previous_status
            .is_some_and(|previous| status_severity(status_number) > status_severity(previous));
    let should_notify_recovery = matches!(result.status, CheckResultStatus::Ok)
        && recovery_count as u64 >= policy.recovery_threshold
        && (notified || flapping);
    let persisted_flapping = if should_notify_recovery {
        false
    } else {
        flapping
    };
    let persisted_transitions = if should_notify_recovery {
        0
    } else {
        transitions
    };
    let persisted_notified = if should_notify_failure || should_notify_escalation {
        true
    } else if should_notify_recovery {
        false
    } else {
        notified
    };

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
                &(failure_count as i32),
                &(recovery_count as i32),
                &(persisted_transitions as i32),
                &persisted_flapping,
                &persisted_notified,
            ],
        )
        .await?;

    if should_notify_recovery {
        send_check_notification(result, None, http_client).await?;
    } else if should_notify_failure || should_notify_escalation {
        send_check_notification(result, None, http_client).await?;
    }
    Ok(())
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
    use super::status_severity;

    #[test]
    fn stale_and_error_severity_rank_above_warning_and_critical() {
        assert!(status_severity(5) > status_severity(3));
        assert!(status_severity(3) > status_severity(2));
        assert!(status_severity(2) > status_severity(1));
    }
}
