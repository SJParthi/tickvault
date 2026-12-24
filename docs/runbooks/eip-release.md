# No fixed public address while the server is off (detach, prove, release)

> **Authority:** owner Quote 68 step 3 (2026-12-24,
> `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md`
> §0), on top of Quote 10 (2026-07-19, verbatim, typos included):
> *"until or unless we flip the real orders static ip is not needed due okay?"*
> Rules: `docs/claude-rules-full/project/websocket-connection-scope-lock.md`
> §"2026-12-24 (SECOND)".
> **Safety order (owner):** VERIFY outbound-without-EIP FIRST, release SECOND.
> **Never** change the address between 08:00 and 15:52 IST on a session day,
> with one exception by hand: step A2.5.
> `terraform-apply.yml` refuses to apply in that band unless it is dispatched
> with `confirm_market_hours=yes`: never use that for the address.

## §0. Where it stands

Read live 2026-12-24 (instance `i-0c3fe906dad5492fc`):

| Fact | Value |
|---|---|
| Server's network card | `associatePublicIpAddress = True`: AWS gives it a new public address at each start once the fixed one is off |
| Subnet | hands out public addresses |
| Fixed address | one, attached (association `eipassoc-018c7b6e85a05be27`) |

The July blocker is gone. It was about the old server `i-0b956d0209231a48b`,
launched before the subnet handed out addresses; that server no longer exists.
Not yet seen on the real server: a start without the fixed address (step A2.2).

**The real danger** is a morning when Dhan refuses the new address. On 1 June
2026 three fresh AWS addresses in a row got HTTP 429. That note concluded the
limit was on the account, not the address, so putting the old address back may
not cure it. It is still the cheapest safe answer.

## §1. What puts the address back by itself

| Part | Where |
|---|---|
| The app records whether Dhan accepts the address: `ok` after ONE main-feed connection held 60 s (a dead connection can read as up for about 30 s); `refused` after 3 failed dials in a row over 2 minutes with none up; `trying` as soon as a socket connects without that proof yet, which takes a `refused` back; `refused_partial` when one socket was accepted and two or more that never connected are refused | `crates/app/src/feed_address_proof.rs`, SSM `/tickvault/<env>/feed-address-status` |
| Every 5 minutes on weekdays (08:31 to 19:26 IST) the start watchdog attaches the kept address when: the server has no public address; or `refused`; or, at 08:46, 08:51 and 08:56 on a trading day, there is no `ok` since this start. It reads the record once more just before attaching | `crates/aws-lambdas/src/address_check.rs` |
| Once an hour it proves its permission without changing anything (`fixed-address fallback ready` in its log) | same |

It never detaches, releases, buys, starts or stops anything. After 08:57 IST a
missing proof never attaches. The swap is silent for sockets that are up: the
app notices after 27 s without a message, then redials, so the feed is back
about 30 to 45 s later. With the address attached it does nothing.

A needed attach that fails trips the existing `start-watchdog-errors` alarm. A
refused permission, or the address held by something else, trips it once a day
(the 08:31 run) and is only a log line in the other runs, so it cannot hide a
server that did not start.

**What it does NOT cover.** `ok` proves one socket. At 08:31 IST only the spot
socket dials; the order-update socket opens at 09:00 and the four contract
sockets (about 20,000 contracts) at about 09:09. If Dhan lets the first one in
and refuses the others, every contract stays dark and nothing puts the address
back. The app writes `refused_partial` about 2 minutes after the first refused
contract dial and the watchdog log repeats it; that is all. Attaching by itself
in session needs the owner's decision first. Until then a person watches (step
A2.5).

What the running app accepted is forgotten when the app restarts: after a
restart, 3 failed dials over 2 minutes with no socket up count as `refused`
again at any hour.

One older helper also attaches the kept address: `scripts/aws-autopilot.sh`
(every 15 minutes on weekdays), only when the running server has no public
address at all. It never looks at whether Dhan accepts the address.

## §2. Stage A1: the safety net (address stays attached)

1. Just before the merge, read the association id again and compare it with
   the `import` block in `main.tf`. A stale id makes every plan fail:
   `aws ec2 describe-addresses --region ap-south-1`.
2. Merge between 09:00 and 15:52 IST on a weekday: the push plans and refuses
   to apply, so the plan can be read first; the 15:52 run applies it.
3. The plan must say **1 to import**, nothing on `aws_eip.tv_app`, and no
   destroy or replace of `aws_eip_association.tv_app`. (The new schedule, the
   role, and the two Lambdas change; that is expected.) Anything else: revert
   before 15:52.
4. **A1 is proven** when all three are seen with the address still attached:
   the app log says `feed address status written` with state `ok` after a
   start; the watchdog log shows that state and `already_attached`; the
   watchdog log says `fixed-address fallback ready`. If the last line is
   missing after 2 hours, read the error code at the start of `the permission
   test gave no answer this hour` in the watchdog log: a throttle
   (`RequestLimitExceeded`) passes by itself; any other code, the same three
   times, means the permission is NOT proven while the address is attached.
   Then do not start A2.

**Rolling A1 back is not a plain revert.** Once A1 is applied, removing
`aws_eip_association.tv_app` from the code makes Terraform destroy the
attachment, and putting `instance` back on `aws_eip.tv_app` does not restore it
in that apply. Revert the Terraform part only together with

```hcl
removed {
  from = aws_eip_association.tv_app
  lifecycle { destroy = false }
}
```

and read the plan: nothing destroyed. The app and Lambda parts revert freely
while the address is attached.

## §3. Stage A2: detach (the address is kept)

1. One change: `attach_eip` default `false`, delete the `import` block, remove
   `prevent_destroy` from `aws_eip_association.tv_app` (or the plan fails), flip
   the `attach_eip` pin in `crates/storage/tests/aws_deploy_safety_guard.rs`.
   **Merge only after the server has stopped for the evening and no drain hold
   is set; never in market hours**, because the 15:52 run would apply it on a
   running server that is still saving the day's data. (This is the opposite of
   A1.) The plan must show exactly **1 to destroy**, the association. Read back:
   address still allocated, association gone.
2. **Two new addresses.** First set `/tickvault/prod/keep-alive-until` to a time
   that covers the whole test (for example `2026-12-29T20:00`, read as IST), or
   the 16:30 stop, the 16:45 check or the hourly curfew stops the server in the
   middle. Then start, check, stop, wait 5 minutes, start again. Each time: a
   public address that is not the kept one, server management online, token
   accepted, a main-feed socket up, status `ok`, no refused dial. **This proves
   the spot socket only.** After the close the contract sockets never dial (they
   wait for live prices), so the other four are first tried at about 09:09 IST
   on the next session day: step A2.5.
3. **One drill** of the fallback. First check that `keep-alive-until` still
   covers it. Server up, outside a session, on a weekday between 15:52 and 19:20
   IST (the check runs Monday to Friday, last at 19:26, and Terraform applies
   are refused before 15:52 even on a weekday holiday): write
   `{"v":1,"state":"refused","written_unix":<now>}` to the status parameter.
   Within 5 minutes the watchdog attaches the kept address. Passed when, within
   60 s of the attach, every socket that was up is back, the app process did not
   restart, and the log shows no `renew_lapsed` line (the swap also cuts the
   app's AWS connections; the lock that keeps one server active renews every
   30 s and stops the app after 90 s without success). Then **stop the
   server** (the drill's `refused` must be older than the next start, or the
   watchdog attaches again) and detach again: `attach_eip = true`, apply, then
   `false`, apply, each time together with `prevent_destroy`. Delete
   `keep-alive-until` afterwards, or set it to a past time.
4. If either check is not recorded as passed by 18:00 IST on the evening before
   the next session, set `attach_eip = true` (with `prevent_destroy`) and trade
   on the fixed address.
5. **The first session morning: a person watches 09:00 to 09:15 IST**, with the
   EC2 console open at Elastic IPs. No person free that morning means no detach:
   go back to the fixed address the evening before. At 09:00 the order-update
   socket is up. **From 09:09 to 09:15**: all five main-feed sockets up after the
   contract dial, no failed dial. In the database:
   `SELECT ts, ws_type, connection_index, event_kind, source FROM ws_event_audit WHERE ts IN today()`,
   and the status is not `refused_partial` (it needs about 2 minutes of refused
   dials, so do not wait for it). If two or more contract sockets have failed
   dials and no connect, **attach the kept address by hand at once** (Elastic
   IPs, Associate, the tickvault server): the spot socket drops for about 30 to
   45 s, against a whole day without contracts. If they are still refused after
   that, the limit is on the account and the address was not the cause. A hand
   attach ends the trial: write it down, and set `attach_eip = true` after the
   close.

**Undo at any time:** `attach_eip = true` with `prevent_destroy` back, applied
outside 08:00 to 15:52 IST.
While the address is detached never roll back the app or the watchdog code, and
never run the `rotate-ip` action of `aws-control.yml` (it would buy a second
address and leave the kept one idle and billed).

## §4. Stage B: release (this is what saves money)

Earliest after 5 session mornings on 5 different addresses, every main-feed
socket and the order-update socket up, no refusal, no re-attach.

**Every one of those mornings, after 09:15 IST, write down** the date, the
server's public address, that it is NOT the kept one, that all five main-feed
sockets and the order-update socket connected, and that the watchdog log since
the evening before has no line `the kept fixed address is attached to the server
again`. A re-attach sends no message, stays until it is undone, and one bad
evening restart is enough to cause it; without this check the count would be of
the same fixed address. Any hit, or any `refused` or `refused_partial`, starts
the count again at zero. The log is kept 7 days, so check daily.

One change, applied after a close:

| What | Where |
|---|---|
| remove `prevent_destroy`, or the plan fails with "Instance cannot be destroyed" | `main.tf` `aws_eip.tv_app` |
| `enable_eip = false` (the watchdog check then turns itself off) | `variables.tf` |
| outputs `elastic_ip` and `ssh_command` become constant text | `outputs.tf` |
| the waste-check exemption | `kept_eip_quiet_until`, `waste-check-lambda.tf` |
| `EXPECTED_EIP` | `.github/workflows/downsize-instance.yml` |
| the `rotate-ip` action and its guards | `.github/workflows/aws-control.yml` |
| the `network/static-ip` seed | `scripts/aws-seed-ssm-parameters.sh` |
| `deploy_eip_is_enabled_by_default` and its neighbours | `crates/storage/tests/aws_deploy_safety_guard.rs` |

`scripts/aws-autopilot.sh` passes with any public address, and
`scripts/aws-upgrade-instance.sh` only warns without a fixed one.

After release no known-good address exists. What to do on a refused morning
then is an open owner question; answer it before the release.

## §5. Money (estimate at $0.005 an hour per address, 18% GST, ₹92.19 a dollar)

| | ₹ a month |
|---|---:|
| Fixed address, attached, all month (today) | 397 |
| Stage A: the kept address is still billed while idle, plus the random one while the server is on | 397 + 96 to 147 |
| After release: only the random one, 176 to 270 hours | 96 to 147 |
| **Saving after release** | **250 to 301** |

Stage A saves nothing and costs a little more. Until 2027-01-31 the daily waste
check does not report the kept address; from then on it does.

## §6. Real orders again: plan at least 7 days ahead

Dhan's fixed-address whitelist has a **7-day modify cooldown**.

1. Fresh dated owner quote in the scope-lock section and daily-universe §7.
2. If it was released: `enable_eip = true` and `attach_eip = true`, which buys a
   **new** address (the old one never comes back). If it was only detached:
   `attach_eip = true`.
3. Register it: `POST https://api.dhan.co/v2/ip/setIP`
   (`{"dhanClientId":"…","ip":"<address>","ipFlag":"PRIMARY"}`), then
   `GET /v2/ip/getIP` must match.
4. Update SSM `/tickvault/prod/network/static-ip` and restore a call to
   `ip_verifier::verify_static_ip_at_boot` before the first live order.

## §7. History

Until 2026-12-24 this file held the 2026-07-19 plan: release bundled with an
instance recreate, because the server of that time could not get an address of
its own. That server was replaced by 2026-08-12 (`i-0c3fe906dad5492fc` is in our
records from that date), so the plan is spent.
Its text is in git history.
