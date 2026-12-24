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
  notificationFailureThreshold: 3
  notificationRecoveryThreshold: 1
  notificationFlappingThreshold: 3
```

- `notificationFailureThreshold` is the number of consecutive non-OK,
  non-Pending results required before the first failure notification.
- `notificationRecoveryThreshold` is the number of consecutive OK results
  required before a recovery notification.
- `notificationFlappingThreshold` is the number of consecutive status
  transitions that cause notifications to be suppressed for flapping.

The defaults are `3`, `1`, and `3`. Flapping is counted as consecutive status
changes; it is intentionally independent of check interval, so short and long
interval checks can use the same policy. Pending results do not count as
failure confirmations or status transitions.

An unchanged failure is not sent again. A meaningful escalation can notify
even after a failure was already confirmed. Once flapping is detected,
notifications remain suppressed until the Check is stable again; recovery is
then reported if recovery confirmation is satisfied.

## Stale checks

If an active or passive Check configured with an interval has no result within
the interval plus `STALE_CHECK_GRACE_SECONDS` (60 seconds by default), it is
shown and evaluated as `Stale`. Never-run checks use their resource creation
time as the baseline. Stale transitions use the same notification policy and
may recover when a fresh result arrives.

## Muting/Unmuting notifications

Sometimes we would like to avoid notifications for a specific check for a certain period.

For this reason, Pinglow allows to mute/unmute notifications.

This is possible by setting the corresponding `muteNotifications` attribute (`true`/`false`) in the `Check` definition.
Furthermore, the `muteNotificationsUntil` attribute allow to specify until which date the notifications should be muted.
Note that not specifying it will mute notificatons for that check until they are explicitly removed.
After the specified time passes, notifications resume automatically, even if `muteNotifications` remains `true` in the Check definition.

Of course, muting notifications by modifiying the corresponding object in Kubernetes is not always the most comfortable way and, 
for this reason, this option is also available through the dedicated [RestAPI](/docs/restapi#operation/process_check_result).