# Runbook — Auth / Token failures

**When to open this page:** a Telegram message says the Dhan token could not be
obtained (`AuthenticationFailed`, `TokenRenewalFailed`), the
`token-remaining-low` alarm fired, or the logs show `DH-901`, `DATA-807`,
`DATA-808`, `DATA-809`, `DATA-810`, `AUTH-GAP-01` to `AUTH-GAP-05`.

**Consequence if not resolved:** without a valid token the feed cannot
reconnect and orders are refused. The app keeps retrying by itself and sends a
message only when it could not get a token. One exception: after `DATA-808` each
connection stops trying after about 5 minutes without a new token, and only a
restart of the app brings it back.

**A login Dhan refuses for good at start** (wrong PIN, blocked account, or the
login code still refused after 2 retries; since 2026-12-25): one Critical
message per refused login. The app then reads the saved details again every 2
to 5 minutes and sends a new login only when the client id, PIN or TOTP secret
has changed, or after an hour. So fix the value in SSM and wait 5 minutes; no
restart is needed. The log says `source="login_held_back"` meanwhile. A first
refused login code is a Low message with no SMS while a retry is left. If Dhan is
so slow that the 90-second limit cuts the retries off, the next try goes on
counting refused codes, so the Critical message still comes. A firewall page
instead of an answer from Dhan is not held: it is tried again as before.

## Alert or code → action (60-second version)

| Emoji | What you see | First action |
|---|---|---|
| 🟢 | `DATA-807`, or a first `DATA-808` / `DATA-809` | Wait 5 minutes. The app refreshes the token once and reconnects by itself. Check that `tv_token_valid` is 1. |
| 🔴 | `DATA-808` and the socket stays parked | The refreshed token was refused too. Check the SSM parameters (step 1), then restart the app. |
| 🔴 | `DATA-810` | The client id is wrong. The app does not retry this one. Fix `/tickvault/prod/dhan/client-id`, then restart the app. |
| 🟠 | `DATA-806` | Not a login problem: see "The data plan is ending". |
| 🔴 | `DH-901` | Check `make errors-summary`. If it happened once, the retry probably worked: `tv_token_renewals_total{result="success"}` went up. |
| 🔴 | "Token could not be obtained" (Telegram) | Do the checklist below in order, then restart the app. |
| 🟠 | `token-remaining-low` alarm (under 4 hours left) | The app should renew by itself. If `tv_token_remaining_seconds` has not gone up after 30 minutes, do the checklist, then restart the app (outside market hours if you can). There is no web address that refreshes the token. |

## The numbers to look at

On the server: `curl -s http://localhost:9091/metrics | grep -E "tv_token_|tv_dhan_data_"`.

| Number | Healthy |
|---|---|
| `tv_token_valid` | 1 |
| `tv_token_remaining_seconds` | above 14400 (4 hours) |
| `tv_token_renewals_total` | `result="success"` grows about once a day; `result="failed"` stays flat; `result="circuit_breaker_halt"` is 0 |
| `tv_token_forced_remint_total` | normally 0; grows when the app replaced a token the broker refused |
| `tv_dhan_data_plan_days_left` | above 14 |

## Root-cause checklist

Work through this in order. Each check takes < 30 seconds.

### 1. SSM parameter health

```bash
# All 3 must return a value. Run on the EC2 via `make aws-ssm`:
aws ssm get-parameter --name /tickvault/prod/dhan/client-id \
  --with-decryption --query Parameter.Value --output text
aws ssm get-parameter --name /tickvault/prod/dhan/client-secret \
  --with-decryption --query Parameter.Value --output text
aws ssm get-parameter --name /tickvault/prod/dhan/totp-secret \
  --with-decryption --query Parameter.Value --output text
```

If any returns empty / "ParameterNotFound": restore from the last
known-good value. The Dhan dashboard has the authoritative copy.

### 2. Static IP registration

Per Dhan rule 7 in `.claude/rules/dhan/authentication.md`, orders are
rejected from unregistered IPs after 2026-04-01. Check:

```bash
curl -s -H "access-token: $TOKEN" https://api.dhan.co/v2/ip/getIP | jq
```

Response must show `ordersAllowed: true` and `ipMatchStatus: MATCH`.

If `ordersAllowed: false`: we're hitting the April-1 enforcement —
`POST /v2/ip/setIP` or `PUT /v2/ip/modifyIP` (latter has a 7-day
cooldown; don't use it unless you're sure).

### 3. Token state inspection

```bash
# On the EC2, in the long-running claude-triage tmux session:
# (or via an MCP tool once the tickvault-logs MCP server is wired)
mcp__tickvault-logs__tail_errors --limit 20 --code DH-901
mcp__tickvault-logs__tail_errors --limit 20 --code DATA-807
```

Look for the pattern: failure at T, retry at T+5s, success at T+6s.
That means the auto-recovery worked — no operator action.

If failure at T, failure at T+5s, failure at T+10s: the auto-rotate
exhausted its retry budget. Manual intervention required.

### 4. TOTP drift

TOTP has a 30s window. If the host clock drifts > 30s from NTP,
programmatic generation fails. Check:

```bash
# Host clock vs NTP
chronyc tracking | grep "System time"
# Should be < 0.5 seconds
```

If drift is large: `sudo chronyc makestep` to force a sync.

## Recovery

### The token could not be obtained

The renewal stops trying after several failed rounds
(`tv_token_renewals_total{result="circuit_breaker_halt"}`). It starts again only
with the app.

```bash
make errors-summary
# Once the cause is fixed (SSM / IP / TOTP), on the server:
sudo systemctl restart tickvault

# Verify:
curl -s http://localhost:9091/metrics | grep -E "tv_token_valid|tv_token_remaining_seconds"
# Expected: tv_token_valid 1, and well above 14400 seconds left
```

### Data API 808/809/810 that do not heal

One 808 is normal and heals by itself (see the table above). If the app tried a
fresh token and the socket is still parked, the login details are wrong:

1. Rotate client-secret in the Dhan dashboard (breaks all existing
   sessions — do this during market hours only if absolutely
   necessary).
2. Update `/tickvault/prod/dhan/client-secret` in SSM.
3. Restart the app.

### The data plan is ending

Dhan's paid data plan has an end date. The app reads it with the profile and
shows the days left as `tv_dhan_data_plan_days_left`. From 14 days before the
end it writes one warning a day: code `DATA-806`, `source = "data_plan_ending"`.
Nothing is sent to Telegram.

1. Renew the plan on the Dhan website, under the data API subscription, before
   the date in `ends_on`.
2. After the renewal the number jumps up at the next profile check. No restart
   is needed.
3. If the plan already ended, the feed gets `DATA-806` and no prices arrive.
   Renew it, then restart the app.
4. `source = "data_plan_end_unreadable"` means Dhan sent a date we could not
   read, so the days left are unknown: look at the date on the website.

## Never auto-triage these

Per the `is_auto_triage_safe()` invariant (enforced by
`test_critical_codes_never_auto_triage`):

- `DH-901`, `DH-902`, `DH-903` — NO auto-action
- `DATA-808`, `DATA-809`, `DATA-810` — NO auto-action
- `AUTH-GAP-01`, `AUTH-GAP-02` — NO auto-action
- `OMS-GAP-03` (CircuitBreaker) — NO auto-action

Every Critical-severity code always escalates to the operator. The
triage rules YAML respects this — `action: escalate` is hard-coded
for all auth-family rules.

## Preventive measures

1. **Pre-market check at 08:45 IST** — the app's boot sequence
   already verifies token validity > 4h, data plan active, segment
   active. If any fails, boot halts with CRITICAL Telegram.
2. **23h scheduled refresh** — arc-swap atomic rotation; the old
   token stays valid for the overlap window so no request drops.
3. **SSM + static IP are the two choke points** — audit both
   monthly.
4. **TOTP clock sync** — chrony runs as a systemd-timer; check its
   health via `chronyc tracking` weekly.

5. **Data plan end date** — when the Dhan data plan has 14 days or less
   left, or has ended, one phone message a day names the end date and the
   days left (High at 3 days or less, Telegram only, noise lock §2.25). Renew the plan on
   the Dhan website. The day's marker is
   `data/state/daily/data-plan-ending-<date>.marker`; if it cannot be read
   or written, no message goes out and one `DATA-806` line with
   `source = "data_plan_message_not_sent"` is logged. An end date that
   cannot be read is a log line only (`source = "data_plan_end_unreadable"`).

## Related files

- `.claude/rules/dhan/authentication.md` — canonical Dhan auth rules
- `.claude/rules/dhan/annexure-enums.md` — DH-* and DATA-* error code spec
- `crates/core/src/auth/token_manager.rs` — arc-swap + retry logic
- `crates/core/src/auth/secret_manager.rs` — SSM fetcher
- `crates/core/src/auth/token_cache.rs` — fast restart cache
- CloudWatch operator-health dashboard — auth-health widgets (the local
  Grafana `auth-health.json` dashboard was retired in the CloudWatch-only
  migration #O1, 2026-05-19)
