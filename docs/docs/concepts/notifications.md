---
sidebar_position: 2
---

# Notifications

Clearly, when a problem arise we would like to be notified. Pinglow supports notifications in the form of messages on Telegram.

It is so possible to define one or more `TelegramChannel` and use them associating to `Checks`.

Below we can find the definition for the `TelegramChannel`, with the `chatId` and the reference to a secret containing the property `botToken`. 

```yaml
apiVersion: pinglow.io/v1alpha1
kind: TelegramChannel
metadata:
  name: main-channel
spec:
  chatId: "-1234567890123"
  botTokenRef: "main-channel-token"
```

For more details about the specific properties please see the [CRDs definition](https://github.com/sbettid/pinglow/blob/main/charts/pinglow/crds/check-script.yaml).

Once a `TelegramChannel` is defined, we can associate it to a `Check` as follows: 

```yaml
apiVersion: pinglow.io/v1alpha1
kind: Check
metadata:
  name: my-service-reachability
  namespace: pinglow
spec:
  scriptRef: check-service
  interval: 300
  secretRefs:
    - my-service-definition
  telegramChannelRefs: 
    - main-channel
```

Note that a check can send notifications also to more than one `TelegramChannel`.

## Notification policy

Pinglow suppresses repeated unchanged failures and can confirm failures before
alerting. The policy is configurable per Check:

```yaml
spec:
  notificationFailureThreshold: 1
  notificationRecoveryThreshold: 1
  notificationFlappingThreshold: 3
```

- `notificationFailureThreshold` is the number of consecutive non-OK,
  non-Pending, non-Stale results required before the first failure notification.
- `notificationRecoveryThreshold` is the number of consecutive OK results
  required before a recovery notification.
- `notificationFlappingThreshold` is the number of consecutive status
  transitions that cause notifications to be suppressed for flapping.

The defaults are `1`, `1`, and `3`. Flapping is counted as consecutive status
changes; it is intentionally independent of check interval, so short and long
interval checks can use the same policy. Pending results do not count as
failure confirmations or status transitions.

An unchanged failure is not sent again. A meaningful escalation can notify
even after a failure was already confirmed.

When flapping is detected, one message marked `FLAPPING` is sent and further
notifications are paused until the check settles. A failure settles when the
same status is received twice in a row, and is then notified once it reaches the
failure threshold. An OK settles when it has been received at least twice in a
row and reaches the recovery threshold, and is then reported as a recovery.
Stale notifications are not paused.

## Stale checks

If an active or passive Check configured with an interval has no result within
the interval plus `STALE_CHECK_GRACE_SECONDS` (60 seconds by default), it is
shown as `Stale`. Never-run checks use their resource creation time as the
baseline.

Stale notifications have their own threshold, independent of the failure one:

```yaml
spec:
  notificationStaleThreshold: 1
```

It is the number of intervals without a result (after the grace period) before
a notification is sent, once per stale period. The default is `1`. With
`interval: 300` and a threshold of `3`, the notification is sent after 960
seconds of silence, checked every 60 seconds.

A non-OK result following a notified stale period is notified immediately. An
OK result is reported as a recovery, according to
`notificationRecoveryThreshold`. Stale transitions do not count towards
flapping, and flapping does not suppress stale notifications or the first
result after them.
